# Plan 16 — A `/changes` feed for the local archive

> **Status: implemented** (phases 1–6). See "Implementation notes" at the end.

> *Expose a monotonic change log over HTTP while the archive backend is running,
> so a client can learn that new instances arrived — for all patients, or for
> one — without re-querying content.*

Companion plan: **dicom-browser plan 41** consumes this endpoint and marks the
affected patient in its tree. The wire contract in §4 is the shared surface;
change it in both repos or in neither.

---

## 1. Problem

DICOMweb has no notification service. A client that wants to know "did anything
new arrive for this patient?" can only re-run QIDO and diff the result, which
costs a content query per client per interval and scales with the number of
clients rather than with the number of changes.

The archive already knows every change the moment it happens. `SubscriptionEvent`
(`src/tui/state.rs:166`) is broadcast on every stored instance from both ingest
paths:

- `src/dimse/scp/handler.rs:326` — C-STORE
- `src/dicomweb/server/stow/handlers.rs:148` — STOW-RS

Today that broadcast has exactly two possible consumers, both FHIR
(`fhir::subscription::start_subscription_delivery_task` and
`fhir::backend_push::start_fhir_backend_push_task`, wired in `src/main.rs:342`
and `:385`), and it is only consumed at all when `[fhir]` is configured. The
event stream is the right source; it just has no non-FHIR sink and nothing
durable behind it.

FHIR Subscriptions remain the right push channel where they are available. This
plan adds the *pull* complement for clients that cannot accept an inbound
webhook — a desktop app on a laptop behind NAT being the motivating case — at a
cost that is O(polls) of an index seek rather than O(polls) of a content query.

Goal: while the archive backend is running, a client can hold a cursor and ask
"what has changed since sequence N?" and get a small answer, usually empty.

## 2. Non-goals

- Not a DICOM standard mechanism, and not presented as one. This is a private
  extension, documented as such in `doc/dcs/`.
- No push. No WebSocket, no long-poll. (§9 notes where long-poll would slot in
  if idle latency ever matters.)
- Not a replacement for the FHIR Subscription path, which stays as it is.
- No retrieval. A change names coordinates; the client fetches through QIDO/WADO
  as it does today.

## 3. Where it mounts

Under the existing DICOMweb mount, as `{mount}/changes` (e.g.
`/dicom-web/changes`).

The alternative — a top-level `/changes` next to `/health`
(`src/dicomweb/server/mod.rs:145`) — keeps a non-standard route out of a
standards namespace, which is the tidier argument. It loses on the two that
matter more:

- **Auth comes free.** `dicomweb_routes` already carries
  `middleware::from_fn_with_state(…, auth::require_auth)`
  (`src/dicomweb/server/mod.rs:140-141`). A change feed leaks patient IDs and
  study UIDs and must never sit outside that layer; `/health` deliberately does.
- **The client already holds the URL.** The browser's `DicomwebBackend` stores
  `base_url` as the mount (`src/backend/dicomweb/mod.rs:70`). `{base_url}/changes`
  needs no URL surgery; a top-level route would require stripping the mount path
  off a configured address, which is exactly the kind of string manipulation
  that breaks on a reverse proxy.

So: one added line in the `dicomweb_routes` builder, inside the existing auth
layer.

**Availability.** The route is registered only when
`config.backend.mode == BackendMode::Archive`. Any other backend mode proxies to
a remote node whose changes the gateway does not observe, and a feed that
silently reported nothing would be worse than a 404.

## 3.1 Discovery — advertise it, don't make clients probe

A client must not have to learn the feed exists by requesting it and
interpreting a 404. The gateway already answers the DICOMweb capabilities
transaction: `OPTIONS {mount}` with `Accept: application/dicom+json` returns the
Annex H document from `CAPABILITIES`
(`src/dicomweb/server/http/handlers.rs:29-72`), and `SEND-RS` is already
advertised there as a non-core service (Supplement 248). A change feed is the
same kind of thing and belongs in the same place.

`CAPABILITIES` becomes a `changes` resource alongside `studies`:

```json
{
  "studies": { "QIDO-RS": {…}, "WADO-RS": {…}, "STOW-RS": {…}, "SEND-RS": {…} },
  "changes": {
    "CHANGES-RS": {
      "description": "Monotonic change log for the local archive (private extension)",
      "mimeTypes": ["application/json"],
      "queryParameters": ["since", "limit", "patient", "level"]
    }
  }
}
```

Three properties make this the right mechanism:

- **The key's presence is the feature flag.** No version number to bump, no
  capability matrix to maintain. `changes` absent → no feed, and a client that
  never asks never sees a 404.
- **`queryParameters` is self-describing.** A client that needs `level=patient`
  (plan 41 §3) can check for it rather than assume it. When §9's `StableStudy`
  or a long-poll `wait` parameter lands, the list grows and old clients are
  unaffected — this is how the contract evolves without versioning.
- **It costs no extra round trip.** `CAPABILITIES` is a `LazyLock` static served
  from memory, and clients that connect already have reason to call OPTIONS.

Since `CAPABILITIES` is a static, it has to become a function of the running
configuration — the `changes` key is present only when the archive backend is
active *and* `[archive] changes` is true (§6). Build it once at startup into
`AppState` rather than per request, keeping the current zero-allocation
behaviour on the hot path.

**A `GET {mount}/capabilities` alias** returning the same document is a
two-line addition if a client would rather not issue OPTIONS (some proxies and
HTTP clients handle OPTIONS poorly). Offer it, but do **not** describe it as
standard conformance in `doc/dcs/` — PS3.18's Retrieve Capabilities transaction
is the OPTIONS form, which is what the gateway implements and tests
(`src/dicomweb/server/tests.rs:225`). The alias is a convenience.

**The FHIR CapabilityStatement** (`/fhir/metadata`) is deliberately *not* used
to advertise this. The feed is not a FHIR resource, the FHIR frontend is
optional and independently mounted, and a client reaching the archive over
DICOMweb should not have to speak FHIR to discover a DICOMweb-adjacent service.
Clients that do speak FHIR already have Subscriptions, which are better.

**404 remains the honest answer** for a gateway that does not serve the feed, so
a client that skips discovery still fails cleanly rather than hanging or
misreading an error page as data.

## 4. Wire contract

```
GET {mount}/changes?since=<seq>&limit=<n>&patient=<PatientID>&level=<instance|patient>
```

| Parameter | Default | Meaning |
|---|---|---|
| `since`   | *absent* | Return changes with `seq > since`. **Absent means "give me the current head and no changes"** — how a client establishes a cursor without replaying history. |
| `limit`   | 100 | Max entries returned. Capped server-side at 1000. Ignored at `level=patient` (see below). |
| `patient` | *absent* | Exact match on DICOM `PatientID`. Absent means all patients. |
| `level`   | `instance` | Granularity — see below. |

### 4.1 `level=instance` — the raw log

```json
{
  "changes": [
    { "seq": 4213,
      "type": "NewInstance",
      "patient_id": "P4711",
      "study_instance_uid":  "1.2.826…",
      "series_instance_uid": "1.2.826…",
      "sop_instance_uid":    "1.2.826…",
      "time": "2026-09-10T10:15:00Z" }
  ],
  "last": 4213,
  "done": true,
  "truncated": false
}
```

- `last` — the highest `seq` in this response, or the current head when
  `changes` is empty. **The client's next `since`.**
- `done` — `false` when the limit truncated the result and more entries are
  already available; the client should poll again immediately with the new
  `last` rather than waiting out its interval.
- `truncated` — `true` when the requested `since` is older than the oldest
  retained entry, so entries were lost to retention (§6). The client must treat
  its view as stale and do a full refresh. This is the one failure mode a naive
  cursor implementation gets wrong, and it is why it is in the contract rather
  than inferred.

`type` is one of `NewInstance` or `Deleted` in this plan. The field is an open
string; §9 adds `StableStudy` without a version bump, and clients must ignore
types they do not know.

### 4.2 `level=patient` — collapsed

The browser needs "which patients changed", not "which of the 3000 instances
arrived". Returning the raw log for a bulk send would make it paginate through
thousands of rows to learn one fact.

```json
{ "patients": ["P4711", "P0815"], "last": 4213, "done": true, "truncated": false }
```

One SQL statement:

```sql
SELECT patient_id, MAX(seq) FROM changes
 WHERE seq > ?1 AND (?2 IS NULL OR patient_id = ?2)
 GROUP BY patient_id
```

Deliberately **not paginated**: the number of *distinct patients* touched since a
cursor is small by nature, and pagination over a grouped query has a subtle
skip-a-row failure mode that is not worth owning. A hard cap of 1000 groups
applies; exceeding it returns `truncated: true` with an empty list, which tells
the client to do a full refresh — the correct response to "everything changed"
anyway.

Rows with a NULL `patient_id` (an instance stored without one) are reported
under the empty string, so they are visible rather than silently dropped.

### 4.3 Status codes

| Code | When |
|---|---|
| 200 | Normal, including an empty result. |
| 400 | Unparseable `since`/`limit`, or unknown `level`. |
| 401/403 | From the existing auth layer. |
| 404 | Archive backend not running, or the feed is disabled in config. |

## 5. Storage

New table, alongside `instances` and `fhir_subscriptions` in
`src/archive/schema.rs`:

```sql
CREATE TABLE IF NOT EXISTS changes (
    seq                 INTEGER PRIMARY KEY AUTOINCREMENT,
    change_type         TEXT    NOT NULL,
    patient_id          TEXT,
    study_instance_uid  TEXT,
    series_instance_uid TEXT,
    sop_instance_uid    TEXT,
    recorded_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_changes_patient ON changes(patient_id, seq);
```

**`AUTOINCREMENT` is load-bearing.** Without it SQLite reuses rowids below the
current maximum after deletions, and retention pruning (§6) would hand out a
`seq` a client has already seen — silently skipping every change in between.
The extra `sqlite_sequence` write per insert is the price of a cursor that means
something.

The table is created by the same additive-migration path the existing schema
uses, so an archive DB from an earlier version gains it on open with no
migration step.

## 6. Retention

Config, in `[archive]`:

```toml
[archive]
changes         = true    # default true when the archive backend runs
changes_retain  = 100000  # entries; 0 = unbounded
```

After each recorder batch, if `changes_retain > 0`:

```sql
DELETE FROM changes WHERE seq <= (SELECT MAX(seq) - ?1 FROM changes)
```

The oldest retained `seq` is cached in memory by the recorder so the handler can
answer `truncated` without a second query on every poll: `truncated = since > 0
&& since < oldest_retained - 1`.

Retention is by count, not age, on purpose — count bounds the disk cost, which
is the thing an operator can reason about. A quiet archive keeping a year of
history costs nothing.

## 7. The recorder

New module `src/archive/changes.rs`: table CRUD, the prune, and the task.

```rust
pub fn start_change_recorder_task(
    store: Arc<ArchiveStore>,
    rx: broadcast::Receiver<SubscriptionEvent>,
    retain: u64,
)
```

Spawned in `src/main.rs` in the `FrontendMode::DicomWeb` and `FrontendMode::Both`
branches, next to the existing FHIR task selection, **unconditionally when the
archive backend is active** — not inside the `if let Some(fhir_cfg)` block.

### 7.1 Two things to get right

**Batch the writes.** A C-STORE burst emits one `SubscriptionEvent` per
instance. One INSERT transaction each would put thousands of small writes in
contention with the ingest writes that matter. The task drains the broadcast
into a buffer and flushes on whichever comes first: 500 events, or 200 ms. One
transaction per flush, following the `insert_rows_batch` precedent
(`src/archive/ingest.rs:83`).

**Resolve `patient_id` by lookup, not by widening the event.**
`SubscriptionEvent` carries `{study_uid, series_uid, sop_uid}` and no patient.
Adding a field means touching both emit sites, and at the C-STORE site the
patient ID is not currently parsed at all — the UIDs come from
`extract_transfer_uids` on the raw bytes. Instead the recorder reads it back:

```sql
SELECT patient_id FROM instances WHERE sop_instance_uid = ?1
```

That is a primary-key hit on a row the store just wrote, it is batched with the
insert, and it leaves the FHIR delivery path untouched. If the row is missing
(the instance was deleted between store and flush) the change is recorded with a
NULL `patient_id` rather than dropped.

### 7.2 Broadcast lag

`start_subscription_delivery_task` already handles `RecvError::Lagged` by
warning and continuing (`src/fhir/subscription.rs:502`). The recorder cannot do
the same quietly: a dropped event is a change that no client will ever see, and
the cursor gives no hint. On `Lagged`, the recorder writes one synthetic entry:

```
type = "Lagged", patient_id = NULL
```

and the handler treats any `Lagged` entry in a client's range the way it treats
retention loss — `truncated: true`. Losing precision is acceptable; losing the
change silently is not.

The channel is 256 deep (`src/main.rs:328`). With a 200 ms flush the recorder is
the fastest consumer, so this should stay theoretical — but it is exactly the
path that will not be exercised in testing.

## 8. Deletions

`ArchiveStore::delete_scope` (`src/archive/delete.rs:48`) emits no
`SubscriptionEvent` today, so a browser watching the feed would see arrivals but
never removals and would show a patient that is gone.

Record deletes **directly in `delete_scope`, inside the same transaction as the
row removal** — not via the broadcast. The scope is already known at that point,
the patient ID is available from the rows being deleted, and the transactional
write means the log cannot claim a deletion that rolled back.

One entry per delete scope, with the UIDs the scope names and the rest NULL:

| Scope | Entry |
|---|---|
| Study | `Deleted`, study UID set, series/sop NULL |
| Series | `Deleted`, study + series set |
| Instance | `Deleted`, all three set |

At `level=patient` a deletion collapses into the same "this patient changed"
signal as an arrival, which is what the browser needs; it re-queries and finds
what is actually there.

## 9. Deferred

**`StableStudy`.** Orthanc emits a resource-stable event once a study has gone
quiet for `StableAge` seconds, which is the natural "the send has finished"
signal. Here it would let a client ignore per-instance churn entirely. The
recorder would keep an in-memory `study_uid → last_seen: Instant` map and a 5 s
sweep emitting `StableStudy` for entries older than the configured age. Not in
v1 because `level=patient` already collapses the burst for the one client we
have; add it when a client wants "study complete" rather than "something moved".

**Long-poll.** `GET /changes?since=N&wait=30` holding the request open until an
event arrives or the timeout expires would cut idle latency to zero and reduce
polls to one per client per 30 s. It needs a wakeup broadcast and careful
shutdown interaction with `src/dicomweb/server/mod.rs`'s graceful stop. Worth it
only if the 30 s poll interval turns out to feel slow.

**Cross-instance sequence.** `seq` is local to one archive DB. Two gateways
sharing an archive directory (not a supported deployment today) would need the
`AUTOINCREMENT` counter to be authoritative for both, which it is — but the
recorder task would double-record. Out of scope; note it before anyone tries.

## 10. Phases

| Phase | Content | Verifiable by |
|---|---|---|
| 1 | Schema + `src/archive/changes.rs` CRUD and prune | Unit tests on a temp DB: monotonic seq across prune, patient filter, group-by collapse |
| 2 | Recorder task + main.rs wiring | Store two instances via STOW, `GET /changes?since=0`, assert two entries with the right patient |
| 3 | HTTP handler + route + `[archive] changes` config | `curl` against a running archive; 404 in non-archive mode; 401 without a token |
| 4 | Capabilities advertisement (§3.1): `CAPABILITIES` becomes config-derived, `changes` key added | `OPTIONS {mount}` with and without the archive backend |
| 5 | Deletions in `delete_scope` | Delete a study, assert a `Deleted` entry in the same transaction |
| 6 | Conformance statement note in `doc/dcs/`, marked a private extension | — |

Phase 4 can land before phase 3 if it helps — advertising a route that does not
exist yet is caught immediately by the phase-4 test, and the browser side (plan
41) needs the advertisement to build against.

## 11. Testing

Machine-independent, in the existing style:

- **Monotonicity across pruning.** Insert 200, prune to 50, insert 10; assert
  every `seq` strictly increases and the new ones exceed the pruned maximum.
  This is the `AUTOINCREMENT` regression test — remove the keyword and it fails.
- **Cursor completeness.** Insert N, read in pages of 7 following `last` until
  `done`, assert the union is exactly N with no repeats and no gaps.
- **`truncated` fires.** Prune below a held cursor, poll with it, assert
  `truncated: true`.
- **`since` absent establishes a cursor.** Insert 10, `GET` with no `since`,
  assert empty `changes` and `last == 10`.
- **Patient filter.** Two patients interleaved; assert the filter returns only
  one and that its `last` still reflects the global head, so a filtered client
  does not re-read the other patient's entries forever.
- **Level collapse.** 500 instances across 2 patients → 2 entries.
- **Delete transactionality.** Force a failure mid-`delete_scope`; assert no
  `Deleted` entry survives the rollback.

- **Advertisement tracks reality.** Extend the existing
  `options_service_root_with_accept_returns_capabilities_body`
  (`src/dicomweb/server/tests.rs:225`): with the archive backend active and
  `changes = true`, assert `changes.CHANGES-RS.queryParameters` contains
  `level`; with `changes = false` or a proxy backend, assert the `changes` key
  is absent **and** that `GET {mount}/changes` returns 404. Advertising a route
  that is not registered — or registering one that is not advertised — is the
  failure this pins down, and it is the one a refactor will reintroduce.

The HTTP layer reuses the existing `src/dicomweb/server/tests.rs` harness.

## 12. Risks

| Risk | Mitigation |
|---|---|
| Write amplification on ingest | Batched flush (§7.1); measure against plan 10's archive benchmarks before and after |
| A client polls at 1 s and multiplies load | The query is one index seek; document a recommended ≥10 s interval, and let the browser default to 30 s |
| `seq` reuse silently skipping changes | `AUTOINCREMENT` + the monotonicity test (§11) |
| Feed reveals patient IDs to any authenticated client | Same exposure QIDO already has behind the same auth layer; no new trust boundary |
| Non-archive gateway looks broken | Clients discover the feed from the capabilities document (§3.1) and never request it; 404 is the fallback for clients that skip discovery |
| Advertisement drifts from the registered routes | Both are derived from the same config predicate, and the phase-4 test asserts them together (§11) |


---

## Implementation notes

All six phases landed. Where the code departs from the plan above, the plan is
wrong and this section is right.

**Where things live.** `src/archive/changes.rs` holds the table CRUD, the prune
and the recorder task; `src/dicomweb/server/changes/handlers.rs` holds the HTTP
handler. The `changes` table and its index are in `src/archive/schema.rs`,
created on open by the same additive path as the rest of the schema, so an
existing archive DB gains them with no migration step.

**Read the head before the rows, and bind the query to it.** §4.1 defines `last`
as "the highest `seq` in this response, or the current head when `changes` is
empty", which leaves a race the plan does not mention: read the rows first and
an entry arriving before the `MAX(seq)` read lands *above* the `last` handed to
the client, and is skipped forever on its next poll. `read_feed` therefore reads
the head first and every query carries `seq <= head`. This is the one ordering in
the module that is not free to change.

**`last` is the head only when the response is complete.** Combining §4.1's
`done` rule with §11's "a filtered client's `last` still reflects the global
head" needs both cases: when `limit` truncated the result, `last` is the final
row returned (anything else skips the remainder); when the client has consumed
everything up to the head, `last` is the head (anything else makes a
`patient`-filtered client re-scan the other patients' entries on every poll
forever). One extra row is fetched (`limit + 1`) to tell the two apart without a
second `COUNT`.

**`changes_head` falls back to `sqlite_sequence`.** §5 protects `seq` from reuse
with `AUTOINCREMENT`, but `MAX(seq)` on an emptied table is NULL, and reporting a
head of 0 would restart numbering below cursors clients already hold. The
count-based prune always keeps the newest row so this should not arise, but the
fallback costs one query on an otherwise impossible path and removes the failure
mode entirely.

**The prune refreshes the cached oldest `seq` itself.** §6 describes the cache as
the recorder's to maintain. Making `prune_changes` do it means the cache cannot
be left stale by a caller that forgets — which the tests, pruning directly,
promptly would have.

**`truncated` covers both ways of losing a change.** Retention loss is the
cached-window comparison from §6; a `Lagged` marker in the client's range is a
separate `EXISTS` query. Both reach the client as the same flag, because the
client's correct response to either is identical.

**`delete_scope` needed its target query widened**, not a second read:
`query_delete_targets` now selects `patient_id` alongside the UID and path, so
the `Deleted` entry carries the patient without another round trip. The entry is
written on the same transaction that removes the index rows, so a rolled-back
delete cannot leave a change claiming it happened
(`a_rolled_back_delete_leaves_no_change_entry`). One entry per scope, as §8
specifies, with the first non-NULL `patient_id` among the removed rows.

**The store carries a `changes_enabled` flag.** `delete_scope` lives below the
config layer and has no other way to know whether to record. `main.rs` sets it in
`start_change_recorder`, alongside spawning the recorder — one place, so the
delete path and the arrival path cannot end up disagreeing.

**`CAPABILITIES` became `build_capabilities(changes_enabled)`**, called once from
`AppState::with_changes`, which sets the `changes_enabled` flag and rebuilds the
document together. `build_router` registers the route from that same flag. That
is what makes §11's "advertisement tracks reality" test able to assert both
halves: there is only one predicate.

**The OPTIONS handlers now take `State`.** Unavoidable once the document stopped
being a `LazyLock` static. `options_response` clones the `Arc`'s contents, so the
hot path still allocates only the response body.

**The DCS had a stale line** claiming the capabilities response "does not yet
advertise SEND-RS support", which it has for some time. Removed while adding
§5.3.2.6 rather than left to contradict the new section two paragraphs below it.

**Also updated:** `doc/openapi.yaml` (the `/changes` and `/capabilities` paths,
the `Changes` tag, the four response schemas), `doc/manual/03_configuration_
reference.md`, `config.toml`, and the config GUI, which gained a change-feed
toggle and a retention field next to the existing `allow_delete` checkbox —
it writes with `toml_edit` and preserved the new keys already, but would have
been the only place the feature was invisible.

**Not implemented, as planned:** `StableStudy`, long-poll, and the
cross-instance sequence note in §9.

**Verified end to end** against a scratch instance on a real archive: STOW of
four instances across two patients produced four `NewInstance` entries with the
right patients; `level=patient` collapsed them to two names; `limit=2` reported
`done: false` with `last` at the second row; the `patient` filter returned one
row with the global head; a study DELETE appended one `Deleted` entry with the
study UID and NULL series/SOP. A restart left the cursor valid and continued
`seq` above the pre-restart head. With `changes = false` the key was absent from
the capabilities document, `GET /changes` returned 404, and the recorder did not
start.

---

## Addendum — `level=series` (implemented)

Added after plan 41 shipped: the browser could mark the patient but not say
*where* under it something changed, and `level=instance` is the wrong tool for
that (a 3000-instance send would be paged through to learn one fact).

**`query_changed_series`** is the same `GROUP BY` as `query_changed_patients`,
one level deeper — `(patient_id, study_instance_uid, series_instance_uid)` —
sharing the 1000-group cap and the not-paginated reasoning of §4.2. Coordinates
the underlying entry did not name (a study-scoped `Deleted` has no series UID)
collapse to the empty string rather than being dropped: "this study changed,
series unknown" is still actionable, and dropping it would hide a real change.

**`collapse: bool` became a `Level` enum.** A third state was the point at which
the boolean stopped naming what it decided.

**`levels` joins `queryParameters` in the capabilities document.** §3.1 argued
that `queryParameters` makes the contract self-describing, which was only half
right: it says the `level` *parameter* exists, and cannot say which *values*
work. A client that needs `series` could not feature-test for it. `levels`
enumerates the accepted values, and the advertisement test now asserts every
level it lists is actually accepted — advertising a value the handler 400s is
the same class of bug as advertising an unregistered route.

**A test had pinned `level=series` as invalid**, written when only two levels
existed. It now uses `study`, which is still not a level. Worth noting as the
shape of assertion that ages badly: pinning a specific *unsupported* value
asserts more than "reject what you do not know".

Also updated: `doc/openapi.yaml` (the `level` enum and a `SeriesChanges`
schema) and `doc/dcs/05_3_dicomweb_services.md` (§5.3.2.6.2 and the capabilities
block).
