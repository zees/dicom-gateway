# Plan 38 — DIMSE backend latency

> *Status: **built 2026-10-20**, uncommitted on `instance-leve-find`. All five
> steps, with the recommended answer to each decision. Verified against a local
> `dcmqrscp`; see [Results](#results). Not tried against a real PACS.*
>
> *Written after the DICOMweb frontend with the DIMSE backend failed against a
> PACS that accepts Explicit VR LE for Study Root FIND (fixed the same day,
> uncommitted on `instance-leve-find`: identifiers re-encoded for the accepted
> transfer syntax, C-GET SCP role selection, the C-STORE-RSP's
> MessageIDBeingRespondedTo, packed C-FIND responses, Error Comments, C-MOVE
> without a final response, a write timeout). Debugging that path showed where
> its time goes. Plan 25 made the **transfer** fast. This plan is about the
> **fixed costs** every request pays before the first result arrives.*

## Motivation

On the PACS that exposed the bug (`PROXY` at 10.20.38.200:104), the gateway's
debug log put **383 ms** between *Opening DIMSE association* and *Sending
C-FIND-RQ*. The whole failed QIDO took 620–770 ms, so negotiating the
association was more than half of it. Nothing else on the path comes close.
The C-FIND itself returned 1290 studies to dcmtk's `findscu` without delay.

That cost is paid far more often than it needs to be:

- **Every operation opens and releases its own association.** `find`
  (`backend/dimse.rs:215`), `echo`, `retrieve` and `store_batch` all go through
  `on_association` (`backend/dimse.rs:139`). It opens a fresh association,
  drives one operation and drops it. A viewer opening a study sends a burst of
  QIDOs (studies, then series, then instances, often once per series), and each
  one pays the 383 ms again.
- **A study or series retrieve opens two associations before its first
  instance.** With the default `parallel_retrieve_threshold = 50`,
  `take_inventory` (`backend/dimse.rs:863`) runs the inventory C-FIND on an
  association of its own (`inventory`, `backend/dimse.rs:1302`). Only then is
  the C-GET association opened. For a scope under the threshold, the inventory
  serves only to decide *not* to split, and that decision costs a whole extra
  association setup.
- **`limit` is applied after the PACS has sent everything.**
  `dicom_json_response` (`dicomweb/server/qido/handlers.rs:50`) pages the
  complete result list. `GET /studies?limit=25` against that PACS still waits
  for, receives and decodes all 1290 studies.

Two smaller things sit on the same path:

- The C-FIND-RQ and C-GET-RQ send their command and identifier as two P-DATA
  PDUs (`scu/cfind.rs`, `scu/cget.rs`). C-MOVE already packs both into one
  (`scu/cmove.rs:101`), and so does the DICOM browser, for this reason. With
  TCP_NODELAY on, this costs a second write and packet per request, not a
  Nagle stall.
- A QIDO identifier is encoded four times. The params are built into Implicit
  bytes, `run_cfind` (`handlers.rs:77`) decodes them into an object,
  `backend::find` encodes that as Implicit again, and `identifier_for_context`
  decodes and re-encodes it for an Explicit context. The CPU cost is negligible
  next to the network, but the chain is easy to misread, which is how the
  Explicit-context bug stayed hidden.

## Decisions

1. **What the association pool (§5) covers.** *Recommended: C-FIND and C-ECHO
   only, at first.* Their contexts are fixed (Study Root FIND, Verification).
   A C-GET's storage contexts depend on the requester and the learned classes,
   and a C-STORE's on the instances, so those associations seldom match an
   idle one. QIDO bursts are where the setups pile up, and C-FIND is
   idempotent, which makes retrying on a stale association safe.
2. **Pool defaults.** *Recommended: on, `idle_association_secs = 20`, at most
   2 idle associations per key.* Twenty seconds is below the idle timeouts
   PACSes commonly use, so the PACS rarely closes an association under us.
   `0` turns pooling off. Idle associations count against `max_connections`
   (see §5.2), so the idle cap keeps the pool from crowding out real work.
3. **When the PACS ignores C-CANCEL (§3).** *Recommended: keep reading after
   the C-CANCEL and discard the rest, then release normally.* The alternative
   is to A-ABORT once the page is full. That is immediate, but the PACS logs
   an abort for every paged query, and the association can't go back to the
   pool. Our own SCP ignores C-CANCEL (plan 15), so between two gateways this
   step saves only the decoding.
4. **Do `limit`/`offset` reach the backend at all?** *Recommended: yes, as
   `FindQuery::max_results = offset + limit + 1`.* The `+ 1` keeps the
   truncation Warning header correct: one result beyond the page proves more
   exist. The archive and DICOMweb backends may ignore it at first, since the
   archive is local and the DICOMweb backend forwards the parameters anyway.
   C-FIND paging was never stable between calls, because the PACS defines the
   order; this changes nothing about that.

## Steps

### 0. Measure first

The Associations tab already files an *associate* phase for every outbound
association (`on_association`). Before changing anything, record against a
local `dcmqrscp`, and against a real PACS only with Christof's say-so:

- the associate time per association;
- associations per QIDO burst: one viewer opening one study (studies, series,
  instances);
- associations and time to first byte for a series retrieve under and over the
  threshold;
- time for `GET /studies?limit=25` against an archive with more than 1000
  studies.

Write the figures into this plan, so each later step has a baseline to beat.

### 1. One PDU per request

`execute_cfind` and `execute_cget_with` send the command and identifier as two
PDVs in one P-DATA-TF, as `drive_cmove_rsp_loop` does. If the two together
exceed the acceptor's maximum PDU length (`acceptor_max_pdu_length`), they go
as two PDUs, as now. That only happens with very large identifiers, e.g.
UID-list C-GETs.

Test: extend the mock SCPs in `scu/tests.rs` to assert that the request
arrives in one PDU.

### 2. The inventory on the C-GET association

`establish_association_cget` (and its TLS variant) also proposes Study Root
FIND. `StorageContexts` is built with room for two service contexts instead of
one, so `learned_capacity` shrinks by one: that is the cost.

`take_inventory` runs on the first C-GET association instead of opening its
own:

- **One share:** the same association goes straight on to the C-GET.
- **Split:** it becomes the first worker's association, and only the extra
  workers open their own.

The recovery pass (`recover`, `backend/dimse.rs:1163`), when it needs an
inventory not taken up front, runs it on the association that just finished
the C-GET, if that association is still up.

If the PACS refuses the FIND context on that association, the inventory goes
back to an association of its own, as now. The C-GET itself must not depend on
the FIND context being accepted.

Test: a mock SCP that counts associations. A series retrieve under the
threshold opens one association, not two.

### 3. Stop the C-FIND at the page

`FindQuery` gets `max_results: Option<usize>` (decision 4). `run_cfind` fills
it from the request's `Page`, and the archive browser passes `None`.

`execute_cfind` takes the limit. Once it holds `max_results` results, it sends
a C-CANCEL-RQ (`C_CANCEL_RQ`, `dimse/mod.rs:52`): command field 0x0FFF,
MessageIDBeingRespondedTo set to the C-FIND's Message ID, and no data set. It
keeps reading until the final response (0xFE00 Cancel, or Success) and discards
any identifiers that still arrive (decision 3).

The inventory and recovery C-FINDs pass no limit: they need every instance.

Tests:
- The mock SCP stops on C-CANCEL: we get exactly `max_results` results, and
  the association stays usable.
- The mock SCP ignores C-CANCEL: we still return `max_results` results and the
  association ends cleanly.
- The QIDO Warning header still appears when there are more results.

### 4. Encode the identifier once

`backend::find` hands the `InMemDicomObject` to the SCU, and `do_cfind` encodes
it once, in the accepted transfer syntax. `identifier_for_context` stays for
the identifiers built as bytes (inventory, retrieve, C-MOVE), where it is a
no-op on an Implicit context.

This step is a cleanup. Do it before §5, so a pooled association never
carries an identifier encoded for some other association's context.

### 5. Reuse associations

#### 5.1 The pool

An `IdlePool` beside the `FairPool`, keyed by everything the association was
negotiated with:

- TLS or plain;
- the presented token (the JWT in the user identity);
- the context set, *find* or *echo* (decision 1).

`on_association` gains a sibling, `on_pooled_association`. It takes an idle
association for the key if there is one, and opens a fresh one if not. After a
successful operation it puts the association back. It does **not** put it back
after an error, a failure status or a cancel that was left draining. Message
IDs keep counting up per association.

An idle association older than `idle_association_secs` is released (A-RELEASE,
not abort), lazily on the next access plus by a sweep every few seconds.

#### 5.2 Accounting against `max_connections`

`max_connections` is the number the PACS's own limit is set against, so an
idle association keeps its `FairPool` permit while it sits in the pool. When an
operation's lease can't get a permit, and idle associations exist that the
operation can't use (wrong key), the oldest one is released and its permit
given up. That keeps the pool from blocking real work, which is what the idle
cap in decision 2 bounds as well.

#### 5.3 Stale associations

A PACS may close an idle association without warning, through its own idle
timeout or a restart. An idle association is only noticed as dead when the
next request fails: the send succeeds into the socket buffer, then the receive
gets a reset or an A-ABORT.

If a pooled association fails **before any response arrived**, the operation is
retried once on a fresh association. That is safe for C-FIND and C-ECHO. A
failure after the first response is reported as now.

#### 5.4 Tokens

A pooled association keeps the identity it was opened with, and a token's
expiry is checked only when the association is established. Reusing an
association could therefore stretch a token past its expiry by up to
`idle_association_secs`, plus the length of the operation.

Keying by token keeps users apart. To bound that stretch as well, an
association also has a maximum age (60 s), after which it is not reused, idle
or not.

#### 5.5 The Associations tab

A row is still one association, but now carries several operations.
`OutboundAssocs`' meter is started when the association is opened and closed
when it is released from the pool, with `carried` summed over its operations.
The per-operation request rows (`BackendRequest`) are unchanged. An operation
on a reused association shows no *associate* phase, which is the point of this
step and how it is measured.

Tests:
- Two sequential C-FINDs with the same key use one association.
- A different token gets a different association.
- An idle association past `idle_association_secs` is released.
- A mock SCP that drops idle associations: the next C-FIND is retried once and
  succeeds.
- With `max_connections = 1` and an idle *find* association, a C-GET still
  gets its permit (§5.2).

## Verification

Against a local `dcmqrscp`. Its default prefers Explicit VR LE, which is the
case that broke today, so it keeps that fix covered. Repeat step 0's
measurements:

- **§2:** a series retrieve under the threshold shows one association in the
  Associations tab.
- **§3:** `limit=25` on a large archive returns after about 26 results'
  worth of time, not the whole list.
- **§5:** a QIDO burst shows one associate phase per key, not one per request.

The real PACS only with Christof's say-so, and not with experimental builds:
a malformed query today took it down for about half an hour.

## Results

Measured 2026-10-20 against a local `dcmqrscp` (dcmtk 3.6.9, prefers Explicit
VR LE) on loopback: release builds of the commit before this plan (`8ecd824`)
and of this plan, the defaults otherwise (`parallel_retrieve_threshold = 50`,
`retrieve_associations = 4`). Associations are counted on the PACS side.
Two runs each, which agreed to within a few milliseconds.

| Scenario | Before | After |
|---|---|---|
| A viewer opening a study: studies, series, instances ×2, plus a first `/studies` | 5 associations, 200 ms | 1 association, 155 ms |
| Series retrieve, 18 instances (under the threshold) | 2 associations | 1 association |
| Series retrieve, 1200 instances (split over 4) | 5 associations, 24.9 s | 4 associations, 24.9 s |
| `…/instances?limit=25` of 1200, first | 76 ms | 46 ms |
| the same, repeated | 76 ms, a new association each | 43 ms, no new association |

- **Association setup** costs ~2 ms on loopback, so the time saved locally is
  small; the counts are what carries over. Against `PROXY`, at 383 ms a
  setup, the viewer's burst saves four setups, about 1.5 s.
- **C-CANCEL:** dcmqrscp honours it (0xFE00). Between the cancel and its
  confirmation 1–220 more matches were already on their way; they are read and
  dropped undecoded. The association then goes back to the pool.
- **The split retrieve** takes the same time before and after: ~83 ms per
  instance per association, close to two ~41 ms delayed-ACK stalls per C-STORE
  sub-operation, which points at dcmqrscp's side. Not something this plan
  touches; not investigated further.
- In the very first run after the laptop resumed, one association of the split
  got no answer from dcmqrscp within the 30 s read timeout, and 300 instances
  were reported missing (dcmqrscp returns no SOPClassUID, so recovery could not
  help). It did not happen again in six further runs, before or after.
- dcmqrscp keeps at most 500 studies per storage area; loading more crashed it
  (a dcmtk bug in its quota eviction). The `limit` test therefore uses one
  series of 1200 instances rather than 1000 studies.

## Out of scope

- Pooling C-GET and C-STORE associations (decision 1). Revisit after §5's
  figures. C-GET retrieves of the same requester classes could share
  associations later.
- Streaming QIDO results to the client as they arrive. `limit` covers the
  common case of a big result list; streaming would change the response path
  for all three backends.
- An Asynchronous Operations Window for C-GET. `dicom-ul` does not negotiate
  one, and plan 25 already spreads large retrieves over several associations.
