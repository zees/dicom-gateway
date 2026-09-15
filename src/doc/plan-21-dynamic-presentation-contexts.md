# Plan 21 — Dynamic presentation contexts for outbound associations

> *Status: proposed 2026-09-14, revised 2026-09-15 to a hybrid (built-in list
> plus recovery) instead of discovering classes before every retrieve; open
> questions 1, 2 and 4 answered the same day (see *Decisions taken*).
> Implemented 2026-09-15 on `improve-gateway-performance` (uncommitted), steps
> 1–11; not yet verified against the relays of 2026-09-13 (see
> *Verification*). The open question on requester transfer syntaxes stays a
> follow-up. Where the code differs from the text below:*
>
> * *C-STORE associations keep one context per (class, transfer syntax), as
>   before (`StorageContexts::add_distinct`); only C-GET collapses a class to
>   one context.*
> * *A delivery of a learned class refreshes its `last_needed` in the file at
>   most once an hour, so ordinary retrieves do not rewrite it.*
> * *The per-instance fallback applies when a UID-list C-GET ends with a
>   failure status, no instances and a failed count of 0.*
> * *Recent recoveries lists passes that issued a second C-GET; genuine
>   failures and impossible recoveries are logged only.*
> * *`ConfigDto` gains the two flags with `#[serde(default)]`;
>   `PROTOCOL_VERSION` is unchanged. The frontend counters live in
>   src/tui/sop_classes.rs, the tab's routes in src/admin/sop_class_routes.rs.*
> * *The DCS gains §5.2.7.6 (C-GET SCU) for the proposal and recovery; §5.2.5.1
>   describes C-STORE proposals.*

## Motivation

An association carries at most **128 presentation contexts**: each needs an odd
ID from 1 to 255. A peer that hard-codes its context set to that ceiling leaves
no room for anything it did not anticipate, and any list that grows towards the
ceiling fails the moment it crosses it.

A second archive in use at our site does exactly that: as **requester** it
proposes one static list of 128 contexts for C-GET, and the same list for
C-STORE. The gateway cannot widen that peer's list. It can accept every class
on it (plan 15), pass the list on unchanged to a PACS behind it (§2a), show
which classes the list lacks (§8), and keep its own proposals from running into
the same wall (§1–§4).

The ceiling only binds the side that **proposes**. As acceptor the gateway
answers whatever a peer proposes; what matters there is whether it accepts the
classes, which is plan 15. This plan is about the gateway's own proposals.

Since 2026-09-13 the gateway's C-GET proposal is a fixed list: every C-GET it
sends to a PACS proposes Study Root GET plus all 89 entries of
`STORAGE_SOP_CLASSES` — 90 contexts, whatever is being retrieved. That fixed a
real loss (key objects, raw data and registrations were not proposed and went
missing), but any class outside the list — a private one, or a standard class
added to DICOM later — is still lost.

Goal: every outbound association stays at or below 128 contexts by
construction, proposes what the requester can actually receive when that is
known, and recovers an instance whose class was not proposed instead of
losing it — without paying anything extra on a retrieve that did not need it.

---

## Current state

### Outbound C-GET (DIMSE backend) — static, 90 contexts

`establish_association_cget` / `_cget_tls` (src/dimse/scu/client.rs:247-281,
:371-406) loop over `STORAGE_SOP_CLASSES` (src/dimse/mod.rs:90, 89 entries).
One context per class: RT classes Implicit VR LE only
(`cget_storage_transfer_syntaxes`, client.rs:65), all others Explicit then
Implicit VR LE.

Measured on 2026-09-13 against the local archive: proposing 89 instead of 17
classes raised association setup from p50 0.11 to 0.19 ms and the association
overhead beyond the C-GET from 0.36 to 0.57 ms. The viewer opens one
association per image, so this is paid per image.

### dicom-ul does not guard the ceiling

`ClientAssociationOptions::create_a_associate_req` numbers proposed contexts
`(2 * i + 1) as u8` with no check (dicom-ul-0.10.0/src/association/client.rs:779).
The 129th context silently gets ID 1 again. The peer receives an invalid
A-ASSOCIATE-RQ and, depending on its implementation, rejects it, aborts, or
routes sub-operations to the wrong context. Nothing in the gateway checks the
count either.

### Outbound C-STORE (push, C-MOVE to a DIMSE destination, DIMSE store)

* `backend::dimse::store` / `store_batch` derive `(class, transfer syntax)`
  pairs from the instances (src/backend/dimse.rs:299-302, :223) — already
  exact, but uncapped.
* `push::negotiate_sop_pairs` (src/push.rs:273-305) asks the backend's
  `list_sop_classes`. The archive and DICOMweb backends answer exactly; the
  **DIMSE backend returns `Ok(None)`** (src/backend.rs:264-277), so push falls
  back to all 89 classes plus the first instance's pair — also uncapped.
* `push_dimse_one` skips an instance whose class has no accepted context
  (src/push.rs:433); plan 15 §5 replaces that with a supplementary
  single-instance association.

### How a missing class shows up today

Since 2026-09-13 a PACS that fails sub-operations is no longer silent, but the
C-GET SCU reads the failed count only when the final status is `0xB000`
(src/dimse/scu/cget.rs:246-268). Every other final status becomes
`GatewayError::DimseStatus` and the count is lost. That matters here: when
**all** sub-operations fail — a single-instance retrieve of an unproposed
class — a PACS answers a failure status, and the gateway's own archive answers
`0xC000` (src/dimse/scp/cget.rs:153-159).

A final C-GET-RSP may also carry an identifier with the Failed SOP Instance
UID List (0008,0058). The SCU loop does not read it; the data PDV is left
unread before release.

### What a PACS can tell us

Checked against the local archive:

* IMAGE-level C-FIND returns `SOPClassUID (0008,0016)`; the SCU already asks
  for it (`instance_return_attrs`, src/dimse/scu/cfind.rs:206-214).
* STUDY-level `SOPClassesInStudy (0008,0062)` is **not** returned. It is an
  optional key, so no PACS can be relied on for it.
* In the Study Root model an IMAGE-level query needs the series UID, so a
  study-scope inventory is one SERIES-level query plus one IMAGE-level query
  per series.
* The Failed SOP Instance UID List is required by the standard on a final
  response with failures, but not every PACS sends it, and it carries no SOP
  Class. It cannot replace the inventory.

---

## Design

The hybrid in one sentence: **propose a known list up front, and pay for
finding out what is actually in the study only when the PACS reports that
something did not arrive.**

### 1. One builder for proposed storage contexts

New module `src/dimse/scu/contexts.rs`:

```rust
/// Storage presentation contexts for one outbound association.
pub struct StorageContexts { /* ordered, deduplicated (class → transfer syntaxes) */ }

impl StorageContexts {
    /// Room left once the association's own service contexts are counted
    /// (Study Root GET, or none for C-STORE).
    pub fn new(service_contexts: usize) -> Self;
    pub fn add(&mut self, sop_class: &str, transfer_syntaxes: &[&str]) -> bool; // false when full
    pub fn len(&self) -> usize;
    pub fn contains(&self, sop_class: &str) -> bool;
    pub fn apply(&self, opts: ClientAssociationOptions) -> ClientAssociationOptions;
}

pub const MAX_PRESENTATION_CONTEXTS: usize = 128;
```

Every SCU builder that proposes storage contexts goes through it:
`establish_association_cget[_tls]` (take a `StorageContexts` instead of
reading `STORAGE_SOP_CLASSES`), `establish_association_cstore[_tls]`, and
push. `add` refuses the 129th context and the builder logs a `warn!` naming
what was left out. The transfer syntax rule from 2026-09-13 moves into the
builder: RT classes Implicit VR LE only, others Explicit then Implicit.

This alone makes dicom-ul's silent wrap-around impossible.

### 2. What a C-GET association proposes

**a) DIMSE requester → the requester's own classes.** When the retrieve
serves a DIMSE C-GET (`dimse::scp::cget::handle_cget`), the requester has
already told the gateway which storage classes it can receive: the storage
contexts accepted on its association (`assoc.presentation_contexts()` with
reason `Acceptance`, minus Q/R and Verification). The gateway proposes exactly
those upstream. It costs nothing and is precise — an instance of any other
class could not be delivered to the requester anyway, so there is no recovery
step (§3) for this case. The requester was itself held to 128 contexts
including at least one Q/R context, and the builder collapses one class
proposed with several transfer syntaxes into one entry, so the gateway's
proposal (those classes + Study Root GET) always fits.

DICOM Browser proposes 14 storage classes, so its per-image C-GETs through a
DIMSE-backend relay drop from 90 contexts to about 15. A peer proposing a
hard-coded set of 127 classes gets that set passed on unchanged.

**b) Everything else → the base list.** WADO-RS through a DICOMweb→DIMSE
relay, push, SEND-RS and C-MOVE-SCP retrieves propose, in this order until the
builder is full:

1. `STORAGE_SOP_CLASSES` (89);
2. `[dimse_client] extra_sop_classes` (plan 15 §1);
3. the backend's learned classes (§4), most recently needed first.

With Study Root GET that leaves 38 places for configured and learned classes
today. A unit test pins that the built-in list alone fits.

### 3. Recovery when the PACS reports failed sub-operations

Only for base-list C-GETs (§2b). C-MOVE needs none: the PACS proposes its own
contexts to the gateway's promiscuous sub-SCP (src/dimse/scu/cmove.rs:228).

**Trigger.** The final C-GET-RSP reports failed sub-operations
(0000,1022) > 0, whatever its status — `0xB000`, `0xA702` or `0xCxxx`. The SCU
loop parses the count for every final status and reads (and discards, apart
from logging) an identifier that follows it.

**Inventory.** `backend::dimse::retrieve` already sees every instance in its
`forward` closure; it records the delivered SOP Instance UIDs. After the first
C-GET's association is released, and still under the same connection-pool
permit, it issues an IMAGE-level C-FIND for the retrieve's scope, returning
SOPInstanceUID and SOPClassUID:

| Scope | Queries |
|---|---|
| Instance | IMAGE level for that instance |
| Series | IMAGE level for the series |
| Study | SERIES level, then IMAGE level per series |

`missing` = inventory − delivered. `unproposed` = the classes of `missing`
that the first association did not propose.

**Decision.**

* `unproposed` is empty → the failures were genuine (the class was proposed
  and the PACS still failed). Report `SubOperationsFailed(n)` as today; no
  second attempt.
* The inventory lacks SOPClassUID, or the C-FIND fails → report as today, with
  one `warn!` explaining that recovery was not possible.
* Otherwise → **second C-GET** for exactly the missing instances of the
  unproposed classes, on a new association proposing only those classes
  (split into several associations if they exceed 127, which never happens
  with real data). The identifier is IMAGE level with the missing SOP
  Instance UIDs as a UID list (list-of-UID matching, PS3.4 C.4.2.2.1),
  grouped per series. A PACS that answers the UID list with a failure and no
  sub-operations gets one C-GET per instance instead.

Instances already delivered are never requested again, so nothing reaches the
client twice. A WADO-RS multipart response receives the recovered parts at
its end, before the closing boundary. The error the retrieve finally reports
counts only the instances still missing after recovery.

**Cost.** Nothing on a retrieve whose classes were all proposed. On a
retrieve that needed recovery: one C-FIND round (per series for a study) plus
one association, once — §4 keeps the next retrieve from paying again.

### 4. Learned classes

Each class recovered in §3 is added to a small set on `Backend::Dimse`:

* capacity: the room the builder has left after the built-in and configured
  lists (38 minus the configured count today);
* least recently needed class evicted first when full;
* **persisted** in `learned-sop-classes.json` in the instance directory
  (`config::base_dir`, beside the config file, where the log directory and
  archive already live). Written on every change — learn, forget, eviction —
  as a temporary file renamed over the old one, the pattern of
  `ConfigDraft::write` (src/config_edit/draft.rs:943-963). Changes are rare,
  so there is no batching.

```json
{
  "version": 1,
  "backends": {
    "PACS_AE@pacs.example:104": [
      { "uid": "1.2.826.0.1.3680043.2.1234.5.1", "first_learned": 1789000000,
        "last_needed": 1789003600, "recoveries": 3, "instances": 41 }
    ]
  }
}
```

Entries are kept per backend identity (called AE, host, port): pointing the
instance at a different PACS loads nothing learned from the old one, and
pointing it back restores it. A missing or unreadable file starts empty with a
`warn!` and is rewritten on the next change; it never stops the instance from
starting.

A viewer loading a private-class series one image at a time through a
DICOMweb→DIMSE relay therefore pays recovery on the first image only, and a
restart does not bring the cost back. Learning a class logs an `info!`.

Learned classes and `[dimse_client] extra_sop_classes` differ in ownership
only: the configured list is never evicted and is reviewed like any other
setting; the learned list maintains itself and is managed from the dashboard
(§8).

### 5. Retrieve hint plumbing

`BackendTrait::retrieve` gains a parameter:

```rust
#[derive(Default)]
pub struct RetrieveOptions {
    /// Storage classes the requester can receive, when it said so.
    pub storage_classes: Option<Vec<String>>,
}
```

Call sites: `handle_cget` (src/dimse/scp/cget.rs:83) fills it from its
association; the WADO-RS handler (src/dicomweb/server/wado/handlers.rs:85)
and both push paths (src/push.rs:161, :252) pass
`RetrieveOptions::default()`. The archive and DICOMweb backends ignore it.
The `Test` backend records it, for the tests below.

### 6. Push to DIMSE destinations

No inventory here. `negotiate_sop_pairs` builds its list through the capped
builder: the archive and DICOMweb backends' exact listing, or for the DIMSE
backend the §2b base list plus the first instance's class. Plan 15 §5's
supplementary single-instance association delivers any instance whose class
did not make it into the association; that is the push-side counterpart of §3
and is taken into this plan's steps if plan 15 has not landed first.

### 7. Observability

* One `info!` per outbound storage negotiation: number of contexts and the
  source — `requester` or `base` (with the learned count) — with the class
  list at `debug!`.
* One `info!` per recovery: instances missing, unproposed classes, instances
  recovered, instances still failed.
* A `warn!` when the builder leaves classes out, naming them.

### 8. Dashboard tab "SOP Classes"

A new admin dashboard tab next to Performance
(src/admin/assets/index.html:34-44), polled only while it is open, like the
Performance tab (src/admin/assets/app.js:674-676). Four sections:

1. **Learned classes** — UID, name (standard dictionary, resolved the way
   `/api/sop-class` already does, src/admin/server.rs:704-714), first
   learned, last needed, recoveries, instances recovered, and the places used
   (e.g. "3 of 38"). A **Forget** button per row removes the class from memory
   and file. No button writes `extra_sop_classes`: saving the config restarts
   the instance (src/admin/config_routes.rs:137-138), so the tab shows the UID
   ready to copy and the config page stays the one place that restarts.
2. **Recent recoveries** — time, scope UID, instances missing, unproposed
   classes, recovered, still failed. In memory, last 100.
3. **Refused at negotiation** (inbound) — peer AE and address, proposed
   abstract syntax, name, times refused, last seen. Fed from the acceptor's
   presentation-context check (src/dimse/scp/handler.rs:238-245). This is the
   list to copy into `[frontend.scp] extra_sop_classes` (plan 15). In memory.
4. **Not offered by the requester** (inbound C-GET) — peer AE, SOP class,
   name, instances that could not be sent, last seen. Fed from the
   sub-operation failure "No presentation context for SOP class"
   (src/dimse/scp/cget.rs:187-188). This is the second archive's case: the
   classes its static list lacks, which no gateway setting can fix. In memory.

Sections 1–2 appear only with a DIMSE backend retrieving by C-GET; sections
3–4 in every mode with a DIMSE frontend. When neither applies the tab is
disabled through `setTabAvailable` (src/admin/assets/app.js:1490), driven by
two new flags in `ConfigDto`, which the hello message already carries
(src/snapshot.rs:137-146).

API, beside the perf routes (src/admin/server.rs:272-274) and behind the same
session and CSRF checks as `POST /api/perf/reset`:

* `GET /api/sop-classes` → `{ capacity, learned, recoveries, refused, not_offered }`
* `POST /api/sop-classes/forget` with `{ uid }`

The counters for sections 3–4 live on `GatewayState` (src/tui/state.rs:174),
bounded (e.g. 256 peer/class pairs, least recently seen dropped); sections 1–2
come from `Backend::Dimse`.

---

## Implementation steps

1. **builder** — `src/dimse/scu/contexts.rs`, `MAX_PRESENTATION_CONTEXTS`, the
   RT transfer syntax rule; unit tests for dedup, cap and the built-in list
   fitting.
2. **C-GET/C-STORE builders** — `establish_association_cget[_tls]` take a
   `StorageContexts`; `establish_association_cstore[_tls]` build through it.
   (src/dimse/scu/client.rs)
3. **C-GET SCU final response** — failed count for every final status;
   read the trailing identifier; return status and count instead of
   turning a failure status into `DimseStatus`. (src/dimse/scu/cget.rs,
   src/dimse/scu/encode.rs)
4. **retrieve options** — `RetrieveOptions` on `BackendTrait::retrieve`; the
   four call sites; `Test` backend records it. (src/backend.rs)
5. **requester classes** — `handle_cget` collects the accepted storage contexts
   of its association into `RetrieveOptions`.
6. **base list + learned set** — `STORAGE_SOP_CLASSES`,
   `[dimse_client] extra_sop_classes`, learned classes; the set lives on
   `Backend::Dimse`, constructed in both backend builders in src/main.rs;
   loaded from and written to `learned-sop-classes.json` in the instance
   directory.
7. **recovery** — delivered-UID tracking, inventory C-FIND, second C-GET with
   UID list and per-instance fallback, learning. (src/backend/dimse.rs,
   src/dimse/scu/cfind.rs)
8. **push** — negotiation through the builder; supplementary association if
   plan 15 §5 is not done yet. (src/push.rs)
9. **logging and counters** — §7; the refused and not-offered counters on
   `GatewayState` (§8). (src/dimse/scp/handler.rs, src/dimse/scp/cget.rs,
   src/tui/state.rs)
10. **dashboard tab** — `GET /api/sop-classes`, `POST /api/sop-classes/forget`,
    the `ConfigDto` flags, the panel and its polling. (src/admin/server.rs,
    src/snapshot.rs, src/admin/assets/index.html, app.js, style.css)
11. **docs** — DCS doc/dcs/05_2_dimse_services.md §5.2.5.1 ("All Storage SOP
    classes listed in 9 are proposed", :29) must describe what is proposed and
    the recovery pass; a manual page for the tab next to
    doc/manual/07_performance_tab.md, including how to move a learned class
    into `extra_sop_classes`; doc/manual/06_operations.md gets the negotiation
    and recovery log lines.

## Tests

* **Builder:** 127 storage classes + Study Root GET build; the 128th storage
  class is refused with a warning; duplicates collapse; the built-in list
  fits.
* **Requester classes reach the backend:** a C-GET SCU proposing three storage
  classes to the SCP — the `Test` backend receives exactly those three in
  `RetrieveOptions`.
* **Relay proposes what the requester accepted:** a mock PACS records the
  A-ASSOCIATE-RQ; a C-GET through the DIMSE backend with a three-class hint
  proposes four contexts, and no recovery runs when it reports a failure.
* **Final status parsing:** failed counts are read from `0xB000`, `0xA702` and
  `0xC000` final responses, with and without a trailing identifier.
* **Recovery:** the gateway's own SCP with an archive backend serves as the
  PACS (it counts no-context sub-operations as failed). A series holding one
  instance of a class outside the base list, retrieved through the DIMSE
  backend, arrives complete after one inventory and one second C-GET; the
  same retrieve again proposes the learned class and runs no recovery.
* **Genuine failure:** a class that was proposed but whose sub-operation fails
  runs the inventory, no second C-GET, and reports `SubOperationsFailed`.
* **No SOPClassUID in the inventory:** today's error, one warning.
* **UID list refused:** a mock PACS failing a multi-UID identifier gets one
  C-GET per missing instance.
* **Ceiling:** a mock PACS that refuses any A-ASSOCIATE-RQ with more than N
  contexts still serves a retrieve whose classes fit N.
* **Persistence:** a learned class survives a restart; entries of another
  backend identity are not loaded; a corrupt file starts empty with a warning
  and is rewritten on the next change; Forget removes the entry from memory
  and file.
* **Tab API:** `/api/sop-classes` lists a learned class, a context refused to
  a test SCU, and a C-GET sub-operation the requester offered no context for;
  Forget without a session or CSRF token is refused.

## Verification

Against the local archive with the relays used on 2026-09-13:

* DICOM Browser → DIMSE→DIMSE relay, per-image CT load: the relay's log shows
  `source=requester` with ~15 contexts; archive association setup back near
  the 17-class figure (p50 ≈ 0.11 ms).
* getscu study C-GET of the MMRO PET/CT study through the DIMSE→DIMSE relay:
  387/387 instances.
* WADO-RS study retrieve through the DICOMweb→DIMSE relay: `source=base`,
  387 parts with closing boundary, no recovery.
* A scratch archive with plan 15's `extra_sop_classes` holding a
  private-class instance: WADO-RS through a DICOMweb→DIMSE relay recovers it
  once, the next retrieve proposes it up front — also after the relay has
  restarted — and the tab lists it.
* The second archive as C-GET requester against the gateway: with plan 15 every
  class on its list is accepted; instances of classes its list lacks appear
  under *Not offered by the requester*, and nothing else is missing.

## Decisions taken (2026-09-15)

* **The second archive is the requester.** It proposes one static list for
  C-GET and the same list for C-STORE. Plan 15 (acceptance) and §2a cover it;
  §8's *Not offered by the requester* shows its gaps.
* **Learned classes are persisted** (§4) **and have their own dashboard tab**
  (§8).
* **No completeness check for now.** A PACS that skips unproposed instances
  and still reports success is not detected. An optional inventory after every
  base-list retrieve can be added later.

## Open question for Christof

**Transfer syntaxes from the requester.** The gateway proposes every non-RT
class to the PACS as Explicit VR LE first, then Implicit, whatever the
requester accepted. When the two disagree, the same data is converted twice: a
PACS that stores Implicit converts to Explicit because the gateway asked for
that first, and the relay converts back because the requester accepted only
Implicit. That is what happened to RT objects before 2026-09-13 (RTSTRUCT
7.5 MB, ~700 ms at the archive), fixed then for RT classes alone. With §2a the
gateway knows the transfer syntax the requester accepted per class and could
propose that one first: the data is then converted at most once, at the PACS,
and the relay forwards it unchanged. It pays off only for requesters whose
choice differs from Explicit-first. In scope, or a follow-up?

## Rejected alternatives

**Discover the classes before every retrieve** (this plan's first revision).
A C-FIND round per new series on every retrieve, plus a cache with TTL,
single-flight and invalidation to make that affordable — paid by every
retrieve to serve the rare one with an unlisted class.

**Keep the static list and only cap it.** Stays at ~90 contexts for every
retrieve and still loses any class outside the list. The hybrid keeps the
list as its base and adds what the list lacks.

**Ask for `SOPClassesInStudy (0008,0062)` once per study.** One query instead
of one per series, but the key is optional and the local archive does not
return it; the code would need the per-series path anyway.

**Repeat the whole C-GET after a failure.** Presentation contexts are fixed
for the life of an association, and a repeated C-GET re-sends what already
arrived. §3 asks only for the missing instances, on an association proposing
only their classes.

**Rely on the Failed SOP Instance UID List.** Not every PACS sends it, and it
has no SOP Class, so the second association could not be built from it.

**Split a study C-GET per series beyond 127 classes.** Not needed any more:
the requester's classes and the base list fit by construction, and recovery
splits its own associations by class.

**Use C-MOVE instead of C-GET.** The PACS then proposes its own contexts to the
gateway's promiscuous sub-SCP, so no list is needed on the gateway's side. It
requires the PACS to reach back to the gateway (routing, firewall, AE
configuration) and does not help a peer whose own proposal is the fixed set. It
stays available (`retrieve_method = "c_move"`) as a per-deployment workaround.
