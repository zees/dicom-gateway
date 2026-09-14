# Plan 21 — Dynamic presentation contexts for outbound associations

> *Status: proposed 2026-09-14, not implemented. Builds on plan 15 (private SOP
> Classes, also not implemented) and replaces its §4 decision to keep the C-GET
> proposal a static list.*

## Motivation

An association carries at most **128 presentation contexts**: each needs an odd
ID from 1 to 255. A peer that hard-codes its context set to that ceiling — as a
second archive in use at our site does — leaves no room for anything it did not
anticipate, and any list that grows towards the ceiling fails the moment it
crosses it.

Since 2026-09-13 the gateway's own C-GET proposal is such a list: every C-GET
it sends to a PACS proposes Study Root GET plus all 89 entries of
`STORAGE_SOP_CLASSES` — 90 contexts, whatever is being retrieved. That fixed a
real loss (key objects, raw data and registrations were not proposed and went
missing), but it trades one static list for a longer one.

Goal: every outbound association proposes the storage contexts **the transfer
actually needs**, stays below 128 by construction, and never depends on a list
that has to be kept long enough.

---

## Current state

### Outbound C-GET (DIMSE backend) — static, 90 contexts

`establish_association_cget` / `_cget_tls` (src/dimse/scu/client.rs) loop over
`STORAGE_SOP_CLASSES` (src/dimse/mod.rs, 89 entries). One context per class:
RT classes Implicit VR LE only, all others Explicit then Implicit VR LE.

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
  pairs from the instances — already dynamic, but uncapped.
* `push::negotiate_sop_pairs` asks the backend's `list_sop_classes`. The
  archive and DICOMweb backends answer; the **DIMSE backend returns `Ok(None)`**
  (src/backend.rs), so push falls back to all 89 classes plus the first
  instance's pair.
* `push_dimse_one` skips an instance whose class has no accepted context
  (plan 15 §5 proposes a supplementary association for it).

### Inbound (gateway as SCP)

The acceptor has no count problem — it answers whatever ≤128 contexts a peer
proposes — but it accepts only the fixed storage list. An unlisted class a peer
proposes is refused. That is plan 15 §1–3 (`extra_sop_classes`,
`accept_unknown_sop_classes`, guardrails) and is not repeated here.

### What a failure looks like today

Since 2026-09-13 a class that was not proposed is no longer silent: the PACS
fails the sub-operation, the gateway reads the failed count from the final
C-GET/C-MOVE response and passes it on (`GatewayError::SubOperationsFailed`) —
a DIMSE requester gets `0xB000` with the instance counted as failed, a WADO-RS
response ends without its closing boundary.

### What a PACS can tell us before a retrieve

Checked against the local archive:

* IMAGE-level C-FIND returns `SOPClassUID (0008,0016)` — usable.
* STUDY-level `SOPClassesInStudy (0008,0062)` is **not** returned. It is an
  optional key, so no PACS can be relied on for it.
* In the Study Root model an IMAGE-level query needs the series UID, so a
  study-scope discovery is one SERIES-level query plus one IMAGE-level query
  per series.

`SOPClassUID` at IMAGE level is not a key every PACS is obliged to return, so
discovery must be allowed to come back empty.

---

## Design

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
    pub fn apply(&self, opts: ClientAssociationOptions) -> ClientAssociationOptions;
}

pub const MAX_PRESENTATION_CONTEXTS: usize = 128;
```

Every SCU builder that proposes storage contexts goes through it:
`establish_association_cget[_tls]` (takes the class list as a parameter instead
of reading `STORAGE_SOP_CLASSES`), `establish_association_cstore[_tls]`, and
push. `add` refuses the 129th context and the builder logs a `warn!` naming
what was left out. The transfer syntax rule from 2026-09-13 moves into the
builder: RT classes Implicit VR LE only, others Explicit then Implicit.

This alone makes dicom-ul's silent wrap-around impossible.

### 2. Where the class list comes from

The DIMSE backend resolves the classes for a retrieve in this order and uses
the first source that answers:

**a) The requester's own contexts.** When the retrieve serves a DIMSE C-GET
(`dimse::scp::cget::handle_cget`), the requester has already told the gateway
which storage classes it can receive: the storage contexts accepted on its
association (`assoc.presentation_contexts()`, minus Q/R and Verification).
Proposing exactly those upstream costs nothing and is precise — an instance
of any other class could not be delivered to the requester anyway. The
requester itself was held to 128 including its own GET context, so the
gateway's proposal (same classes + Study Root GET) fits as well.

DICOM Browser proposes 14 storage classes, so its per-image C-GETs through a
DIMSE-backend relay drop from 90 contexts to about 15.

**b) Discovery from the PACS.** For retrieves without a DIMSE requester —
WADO-RS through a DICOMweb→DIMSE relay, push, SEND-RS — implement
`list_sop_classes` for the DIMSE backend with C-FIND, on one association:

| Scope | Queries |
|---|---|
| Instance | IMAGE level for the instance's **series** (fills the cache for its neighbours) |
| Series | IMAGE level for the series |
| Study | SERIES level, then IMAGE level per series |

Responses without `SOPClassUID` make the result `None` → fall through to (c).

**c) The static fallback.** `STORAGE_SOP_CLASSES` plus plan 15's
`extra_sop_classes`, through the builder, so it is capped like everything else.
A unit test pins that the built-in list alone fits.

### 3. Discovery cache

A viewer retrieving 112 images one C-GET at a time through a DICOMweb→DIMSE
relay must not trigger 112 discoveries. `Backend::Dimse` gains a small cache:

* key `(study UID, series UID)` → distinct SOP classes of that series;
* bounded (e.g. 1024 series) with a short TTL (e.g. 60 s);
* concurrent lookups of the same series share one C-FIND (single-flight), so a
  burst of ten parallel image retrieves issues one query, not ten;
* an entry is dropped when a retrieve that used it ends in
  `SubOperationsFailed`, so a series that changed under the cache is
  rediscovered on the next retrieve. The failed retrieve itself is not
  repeated: a C-GET retry would deliver the already-sent instances twice.

### 4. Retrieve hint plumbing

`BackendTrait::retrieve` gains a parameter:

```rust
#[derive(Default)]
pub struct RetrieveOptions {
    /// Storage classes the requester can receive, when it said so.
    pub storage_classes: Option<Vec<String>>,
}
```

Call sites: `handle_cget` fills it from its association; the WADO-RS handler
and both push paths pass `RetrieveOptions::default()`. The archive and DICOMweb
backends ignore it. The `Test` backend records it, for the tests below.

### 5. Splitting a study C-GET that needs more than 127 classes

If a study-scope retrieve resolves to more classes than fit, the DIMSE backend
issues one C-GET **per series**, each on its own association with that series'
classes. Realistic studies are nowhere near this; the path exists so the
failure mode is "slower", never "invalid association".

### 6. Push to DIMSE destinations

Push already asks `list_sop_classes`; with §2b it gets a real answer from a
DIMSE backend instead of the 89-class fallback, and §1 caps it. Plan 15 §5's
supplementary single-instance association for an instance whose class was not
negotiated is the necessary complement and is taken into this plan's steps if
plan 15 has not landed first.

### 7. Observability

One `info!` per outbound storage negotiation: number of contexts proposed and
their source — `requester`, `discovered`, `cached` or `fallback` — with the
class list at `debug!`. When the builder has to leave classes out, the `warn!`
names them.

---

## Implementation steps

1. **builder** — `src/dimse/scu/contexts.rs`, `MAX_PRESENTATION_CONTEXTS`, the
   RT transfer syntax rule; unit tests for dedup, cap and the built-in list
   fitting.
2. **C-GET/C-STORE builders** — `establish_association_cget[_tls]` take a
   `StorageContexts`; `establish_association_cstore[_tls]` build through it.
   (src/dimse/scu/client.rs)
3. **retrieve options** — `RetrieveOptions` on `BackendTrait::retrieve`; the
   four call sites (src/dimse/scp/cget.rs, src/dicomweb/server/wado/handlers.rs,
   src/push.rs ×2); `Test` backend records it. (src/backend.rs)
4. **requester classes** — `handle_cget` collects the accepted storage contexts
   of its association into `RetrieveOptions`.
5. **discovery** — DIMSE `list_sop_classes` via C-FIND at the scopes above,
   one association per discovery. (src/backend/dimse.rs, src/dimse/scu/cfind.rs)
6. **cache** — TTL + size bound + single-flight + invalidation on
   `SubOperationsFailed`; constructed with the backend in both builders in
   src/main.rs.
7. **resolution in retrieve** — requester → cache/discovery → fallback;
   per-series split beyond the cap. (src/backend/dimse.rs)
8. **push** — negotiation through the builder; supplementary association if
   plan 15 §5 is not done yet. (src/push.rs)
9. **logging** — §7.
10. **docs** — DCS doc/dcs/05_2_dimse_services.md §5.2.5.1 ("All Storage SOP
    classes listed in 9 are proposed") must describe the resolution order;
    a short section in doc/manual/06_operations.md on what the log lines mean.

## Tests

* **Builder:** 127 storage classes + Study Root GET build; the 128th storage
  class is refused with a warning; duplicates collapse; the built-in fallback
  list fits.
* **Requester classes reach the backend:** a C-GET SCU proposing three storage
  classes to the SCP — the `Test` backend receives exactly those three in
  `RetrieveOptions`.
* **Relay proposes what the requester accepted:** a mock PACS records the
  A-ASSOCIATE-RQ; a C-GET through the DIMSE backend with a three-class hint
  proposes four contexts.
* **Discovery:** a mock PACS answering SERIES and IMAGE C-FINDs with
  `SOPClassUID` yields the distinct classes; answers without it yield `None`
  and the retrieve uses the fallback.
* **Cache:** two retrieves in the same series issue one discovery; ten
  concurrent ones issue one; a retrieve ending in `SubOperationsFailed` drops
  the entry.
* **Ceiling:** a mock PACS that refuses any A-ASSOCIATE-RQ with more than N
  contexts still serves a retrieve whose classes fit N.
* **Split:** a study resolving to more than 127 classes is retrieved per series
  and arrives complete.

## Verification

Against the local archive with the relays used on 2026-09-13:

* DICOM Browser → DIMSE→DIMSE relay, per-image CT load: the relay's log shows
  `source=requester` with ~15 contexts; archive association setup back near
  the 17-class figure (p50 ≈ 0.11 ms).
* getscu study C-GET of the MMRO PET/CT study through the DIMSE→DIMSE relay:
  387/387 instances.
* WADO-RS study retrieve through the DICOMweb→DIMSE relay: `source=discovered`,
  then `cached` for per-instance retrieves of the same series; 387 parts with
  closing boundary.
* The second archive with the hard-coded context set: a retrieve through the
  gateway that fails today completes.

## Open questions for Christof

1. **Which direction hits the ceiling at the second archive?** When it is the
   *requester* (its C-GET SCU proposes its fixed set to the gateway), §2a makes
   the gateway follow that set and plan 15 decides whether the gateway accepts
   all of it. When it is the *PACS behind the gateway*, §2b/§3 keep the
   gateway's proposal small. The design covers both; the answer decides which
   verification matters and whether plan 15 has to land first.
2. **Discovery cost.** On loopback a C-FIND round costs 1–7 ms; over a WAN it is
   several round trips per new series. Acceptable, or should discovery be
   switchable per backend (`[dimse_client] discover_sop_classes = true`)?
3. **Cache TTL and size** — 60 s / 1024 series as defaults, not configurable?
4. **Transfer syntaxes from the requester.** With §2a the gateway also knows
   which transfer syntax the requester accepted per class and could propose
   that first, avoiding a transcode at the relay. RT classes would stay
   Implicit-only. In scope, or a follow-up?

## Rejected alternatives

**Keep the static list and just cap it.** Stays at ~90 contexts for every
retrieve, pays the setup cost per image, and still fails the moment a class
outside the list is needed — the problem this plan exists to remove.

**Ask for `SOPClassesInStudy (0008,0062)` once per study.** One query instead
of one per series, but the key is optional and the local archive does not
return it; the code would need the per-series path anyway.

**Renegotiate after a failed sub-operation.** Presentation contexts are fixed
for the life of an association; a C-GET cannot add a context mid-transfer, and
repeating the C-GET on a new association re-sends what already arrived.

**Use C-MOVE instead of C-GET.** The PACS then proposes its own contexts to the
gateway's promiscuous sub-SCP, so no list is needed on the gateway's side. It
requires the PACS to reach back to the gateway (routing, firewall, AE
configuration) and does not help a peer whose own proposal is the fixed set. It
stays available (`retrieve_method = "c_move"`) as a per-deployment workaround.
