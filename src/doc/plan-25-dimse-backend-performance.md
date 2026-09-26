# Plan 25 — DIMSE backend transfer performance

> *Status: **implemented 2026-09-20** on `improve-gateway-performance`,
> uncommitted — all nine steps. `cargo test` passes (639 + 140 + 27) and
> `cargo clippy --all-targets` adds no warning. **Nothing is verified against a
> real PACS yet**: the Verification list below is still to run, and the figures
> the Performance tab now shows are unconfirmed.*
>
> *Written after reviewing the DICOMweb frontend with the DIMSE backend, the
> last of the three frontend/backend pairings (plans 8–10 covered the archive,
> plans 21–24 the DIMSE frontend with the DICOMweb backend).*
>
> **Decisions 3, 6 and 8, confirmed.** 3: parallel retrieve is **on by
> default** — `parallel_retrieve_threshold = 50`, `retrieve_associations = 4`,
> and `0` switches it off. A study or series retrieve past the threshold
> therefore costs one inventory C-FIND it did not cost before; an instance
> retrieve is exempt, since one instance is never worth splitting. 6: an
> untagged sub-operation with several moves in flight is refused (0xA700), and
> every move in flight counts it as a failed sub-operation of its own, since
> none can prove it was not theirs. 8: §7 was built, last.
>
> **Where the build departs from the sketch below.**
>
> - *§1.3, the phase helpers.* Not methods on `BackendRequest` after all. The
>   SCU is synchronous and layered — `collect_pdata` is four calls below the
>   backend, and a C-MOVE's sub-operation sessions run on threads of their own —
>   so a `&mut BackendRequest` could not reach them without a signature change
>   per layer and a mutex for the sessions. `BackendRequest::driver()` instead
>   hands out a cloneable, `Send` `DimseDriver`; the backend enters it on the
>   thread driving the association, and the SCU calls
>   `perf::dimse::{associating, requested, receiving, sending_span, received,
>   sent}`, which act on whatever the calling thread is driving and do nothing on
>   a thread driving none. `requested` and `receiving` together keep *wait* (the
>   peer's first response) apart from *stream* (everything after it) with no
>   double counting. The C-MOVE listener, which learns whose instance it has only
>   after parsing the C-STORE-RQ, uses `DimseDriver::streamed(since)` instead,
>   backed by a new `OpMeter::open_span_at`. `permit` is an `async` method on
>   `BackendPhases`: the permit is per operation, a row is per association.
> - *Decision 5, the retrieve pool.* One `FairPool` of `max_connections` for
>   **every** outbound association, not a second pool beside the semaphore. A
>   second pool would raise the gateway's total concurrent associations above the
>   configured `max_connections`, which is exactly the number a PACS's own limit
>   is set against. `FairPool`'s share — `max_connections / live operations` —
>   gives decision 5's actual goal within one budget: a study download cannot
>   leave a QIDO C-FIND queued behind it. **Worth a second look.**
> - *§6.2.4, lazily started workers.* Workers are started eagerly, one per
>   share, up to `retrieve_associations`. The threshold already keeps small
>   retrieves on one association, and a slow requester idles the extra
>   associations through the bounded channel rather than costing CPU. What the
>   sketch did not cover is a share whose association the PACS refuses: it goes
>   back to the queue once, so the remaining associations finish it, and only a
>   share nobody could take counts its instances as failed. A retrieve that
>   delivered nothing at all still fails outright.
> - *§7's shape.* `BackendTrait::store_stream(instances, outcomes, token)` over
>   two channels rather than `impl Stream`: a default body cannot spawn a task
>   borrowing `&self`, and channels are what `retrieve` already uses. The DIMSE
>   implementation keeps one association and re-negotiates only when an instance
>   turns up whose `(SOP class, transfer syntax)` pair the open association does
>   not carry — more robust than negotiating from the first instance alone. The
>   other backends batch in `STREAM_BATCH` (16) as instances arrive.
> - *§3, the archive's channel.* Raised to 16, not 32: the archive has no
>   `ReadAheadBudget`, so its bound is the item count times
>   `STREAM_FROM_FILE_MIN`, and 16 is what makes that the same 64 MiB the other
>   two backends are held to.
> - *Smaller.* `ArchivePhases` became `BackendPhases` with two constructors
>   (`archive()`, `dimse()`) and no alias. `config.toml` has no `[dimse_client]`
>   section to put commented examples in; the manual's reference table documents
>   the three new keys. A streamed STOW-RS overlaps *receive* and *backend*, so
>   its **Gateway** figure in the Performance tab reads 0.*

## Motivation

A WADO-RS retrieve served from a DIMSE backend is one C-GET (or C-MOVE)
association, instances arriving strictly one after another
(`backend/dimse.rs:179-236`). For C-GET that is a round trip per instance: the
gateway sends the C-STORE-RSP only after handing the instance on
(`scu/cget.rs:242`, deliberately, for back-pressure), and `dicom-ul` negotiates
no Asynchronous Operations Window, so the PACS waits for that response before
sending the next instance. On a 30 ms link a 2000-instance study spends about a
minute on round trips alone.

The DICOMweb backend had the same shape and no longer does:
`retrieve_series_parallel` (`backend/dicomweb.rs:262`) fans instance GETs out
across a shared `FairPool`. The DIMSE backend has the ingredient it needs for
the same treatment — `inventory()` (`backend/dimse.rs:634`) already lists a
scope's series and SOP UIDs in one C-FIND and is proven on the C-GET recovery
path — but nothing uses it up front.

Four smaller things hold the same path back:

- Outbound associations request `dicom-ul`'s default maximum PDU length of
  32762 bytes. Nothing in `scu/client.rs` calls `.max_pdu_length()`, and on a
  C-GET the *requestor's* maximum is what bounds the C-STORE PDUs the PACS
  sends back. The gateway's own SCP advertises 262144
  (`dimse/scp/handler.rs:135`), so it accepts eight times what it asks for.
- The retrieve channel is four instances deep (`backend/dimse.rs:189`) while
  `ReadAheadBudget` already bounds memory at 64 MiB (`backend/readahead.rs:32`).
  For 512 KB slices the byte budget never binds — the item count does, and the
  C-MOVE listener's sixteen concurrent sub-operation sessions
  (`scu/cmove.rs:215`) all queue behind those four slots.
- That listener polls `accept` with a 10 ms sleep (`scu/cmove.rs:248-268`): up
  to 10 ms before the first sub-operation is served, and 10 ms *per instance*
  against a PACS that opens an association per sub-operation.
- It binds `0.0.0.0:<move_port>` per retrieve (`scu/cmove.rs:84`), so with
  `retrieve_method = "c_move"` the second concurrent WADO-RS request fails its
  bind with `EADDRINUSE` while the permit semaphore happily allows ten.

And none of it is measurable: `AssocMeter::outbound` (`perf.rs:1530`) is
constructed only in `push.rs`, so the backend's own associations never reach
the Associations tab, and `Phase` (`perf.rs:634`) has nothing for DIMSE, so the
backend wait is one number. Plan 23 named this as its own follow-up ("Out of
scope — The DIMSE backend"). It comes first here, because without it none of
the rest can be confirmed.

On the store side, STOW-RS buffers the entire request body into memory before
the first C-STORE leaves the gateway (`dicomweb/server/stow/handlers.rs:123-150`),
and `deliver_batch` (`backend/dimse.rs:294`) is then serial over one
association.

## Decisions

| # | Question | Decision |
|---|---|---|
| 1 | Order | Instrumentation (§1) first; then the three cheap independent fixes (§2–§4); then the shared listener (§5) that §6 needs for C-MOVE; then parallel retrieve (§6); §7 separately |
| 2 | How the backend finds the operation | As the archive and the DICOMweb backend do: the task-local meter of `OpMeter::backend`, carried into `spawn_blocking` by a handle. No meter through `BackendTrait` |
| 3 | Is parallel retrieve on by default | **No** — opt-in, like `parallel_retrieve_threshold` for the DICOMweb backend. A PACS that tolerates one association must not change behaviour on upgrade *(confirm)* |
| 4 | How a parallel retrieve is split | By series, from one inventory C-FIND. A series larger than the per-association share is split further into UID lists; `CGetRequest.per_instance` already handles a PACS that refuses a list |
| 5 | Retrieve pool | A second `FairPool`, separate from the `max_connections` semaphore, so a study download cannot starve QIDO C-FINDs (the current permit is held for the whole transfer, paced by the HTTP client) |
| 6 | Sub-operation routing for the shared C-MOVE listener | Move Originator Message ID (0000,1031), with a fallback to the single in-flight move when the PACS omits it (type 3). More than one move in flight and no tag: the move fails rather than mis-routing *(confirm)* |
| 7 | Maximum PDU length | New `dimse_client.max_pdu_length`, default 262144 — the same default and name as `frontend.scp.max_pdu_length` |
| 8 | §7 (streaming STOW-RS) in this plan | Yes, as the last section, but implementable on its own *(confirm — it is the one part that is not about retrieve)* |
| 9 | Retention / wire | As plan 23: in memory, lost on reset and restart, DTOs in `snapshot.rs`, `PROTOCOL_VERSION` unchanged |

---

## 1. The DIMSE backend in the Performance tab

Nothing here changes transfer behaviour; it is what makes §2–§7 verifiable.

### 1.1 Carrying the meter into the backend's blocking work

`ArchivePhases` (`perf.rs:705`) is exactly the handle needed — `current()` from
the task-local, `spawn_blocking` / `spawn_detached` that time the thread wait,
`handoff()` before each channel send — but it is named and documented for the
archive. Generalise it:

- Rename the struct to `BackendPhases`, keep `pub type ArchivePhases =
  BackendPhases` or update the archive's call sites in one pass (six in
  `backend/archive.rs`). `db()`, `file()` and `streamed_read()` stay archive-only
  methods on it; the new DIMSE methods sit beside them.
- Add a `dimse: AtomicBool` to `MeterInner` beside `phased` and `relayed`, set
  by the first DIMSE request timed, marking the record as carrying a DIMSE split.

`backend/dimse.rs` takes a handle in `echo`, `find`, `retrieve`, `store`,
`store_batch` and passes it into the `spawn_blocking` closure. `retrieve`
already spawns a detached reader task, so it uses `spawn_detached` and calls
`handoff()` before each `tx.blocking_send` — this is what makes *resume* mean
the same thing for this backend as for the other two.

### 1.2 Phases

New `Phase` variants, timed with the existing `OpenSpans` union logic so
parallel associations are not counted twice:

| Phase | Opens → closes | Where | Reads as |
|---|---|---|---|
| **permit** | `acquire_permit` called → permit granted | `backend/dimse.rs:73` | `max_connections` too low, or other operations hold the slots |
| **associate** | TCP connect started → A-ASSOCIATE-AC received (including the rejection retry pauses of `retry_rejected`) | `scu/client.rs:176`, `:195` | handshake cost; large against a slow or busy PACS, and it is per operation because nothing is pooled |
| **wait** | request PDU sent → first response PDU for it | `execute_cfind`, `execute_cget_with`, `drive_cmove_rsp_loop`, `execute_cstore` | the PACS thinking: query planning, or the first instance being fetched from its storage |
| **stream** | awaiting further P-DATA of a transfer | `collect_pdata` (`scu/cget.rs:99`), the C-MOVE listener's receive loop | bandwidth from the PACS. **Not** the wait in `ReadAheadBudget::admit_blocking` or `tx.blocking_send` — that is the HTTP consumer being slower, i.e. delivery |
| **send** | first byte of a C-STORE dataset written → C-STORE-RSP | `scu/cstore.rs:55` | bandwidth to the PACS, for STOW-RS |
| **resume** | existing field, see §1.1 | | the gateway's workers are busy |

The *stream* phase must exclude the handoff wait, or a slow WADO-RS client
would read as a slow PACS. `collect_pdata` therefore opens the span around
`assoc.receive()` only, not around the loop.

### 1.3 Request rows and outbound associations

Plan 23's `BackendRequest` (`perf.rs:1080`) already carries everything a DIMSE
operation needs — a row with `queued_us`, `sent_us`, `headers_us`, `done_us`,
bytes in and out, an outcome, and the 50-row ranked retention with a 20 000-row
global budget. Reuse it rather than building a second mechanism:

- `RequestKind` gains `CFind`, `CGet`, `CMove`, `CStore`, `CEcho`. `method`
  becomes the DIMSE command name, `path` the retrieve scope (`study/<uid>`,
  `series/<uid>`, `instance/<uid>` — UIDs are not patient data, so no
  redaction is needed), `status` the DIMSE status word rendered as `0xB000`.
- Its phase helpers are `async fn`s taking futures. The DIMSE backend is
  synchronous, so add closure-taking counterparts beside them —
  `permit_wait`, `associating`, `waiting`, `streaming`, `sending` — each
  `fn(&mut self, impl FnOnce() -> T) -> T`. The async ones stay as they are.
- One row per DIMSE *operation*, not per instance: a C-GET of a whole study
  is one row whose `headers_us` is the first instance and whose `bytes_in` is
  the study. With §6 a study retrieve becomes N rows, one per association,
  and the detail dialog's waterfall then shows the parallelism and the pool
  wait exactly as it does for the DICOMweb backend.

Outbound associations: `backend/dimse.rs` builds an `AssocMeter::outbound`
around every association it opens, as `push.rs` does. Plan 23 asked for these
to be told apart from move-destination associations; add a `purpose` field
(`backend` / `destination`) to `AssocRecord` and `AssocRecordDto` and a column
or badge in the Associations tab, rather than a second record type.

### 1.4 Wire and dashboard

Following plan 23 field for field:

- `snapshot.rs`: `DimsePhasesDto { permit_us, associate_us, wait_us,
  stream_us, send_us, resume_us, associations, instances, bytes_in,
  bytes_out }`; `OpRecordDto.dimse`, `OpStatsDto.dimse` (means);
  `AssocRecordDto.purpose`.
- `admin/assets/app.js`, `index.html`, `style.css`: `backendCell` learns a
  third split (`associate 30 ms · wait 120 ms · stream 2.4 s`); the operation
  detail breakdown gets the sub-bars; the existing backend-requests summary
  table and waterfall pick up the new kinds with no structural change.
- `doc/manual/07_performance_tab.md`: a *DIMSE split* section beside *Archive
  split* and *DICOMweb split*.

## 2. Maximum PDU length on outbound associations

`DimseClientConfig` gains `max_pdu_length: u32`, serde default 262144, doc
comment pointing at `frontend.scp.max_pdu_length`. Plumbed the way
`max_connections` is: `config.rs` (field, default fn, parse test),
`config_edit/draft.rs` (`DimseClientEdit` field ~line 150, load ~583, save
~837), `admin/form.rs` (~529), `bin/config_gui/components.rs` (~266),
`config.toml` as a commented example, `doc/manual/03_configuration_reference.md`.

Applied in **every** establisher in `scu/client.rs` — all ten
`establish_association_*` functions — via `.max_pdu_length(cfg.max_pdu_length)`
on the `ClientAssociationOptions`, and in the C-MOVE sub-operation listener's
`ServerAssociationOptions` (`scu/cmove.rs:279`), which today also takes the
32 KB default. `execute_cstore` already sizes its fragments from
`acceptor_max_pdu_length`, so the send side needs no change.

`doc/dcs/07_network_communication.md` states 65535 bytes for the SCU in two
places (lines 10 and 95). That is wrong today — the real value is 32762 — and
becomes 262144, configurable, with this change. `doc/dcs/06_configuration.md`
gains the row.

## 3. Read-ahead depth

`backend/dimse.rs:189`: `mpsc::channel(4)` → a depth that lets the byte budget
do the bounding. Sixteen is the number of sub-operation sessions the C-MOVE
listener serves, so **32** leaves headroom for both paths without making the
64 MiB budget irrelevant. `backend/archive.rs:108` has the same 4 and the same
budget; raise it too, in the same commit, so the three backends agree.

No configuration: `READ_AHEAD_BYTES` is the knob that matters and it already
exists.

## 4. The C-MOVE listener's accept loop

`scu/cmove.rs:240-270`. Replace the non-blocking `accept` + `sleep(10ms)` with
a blocking accept on a listener that is woken at shutdown:

- keep the listener blocking, with `set_read_timeout` irrelevant for `accept`;
- the accept thread blocks in `listener.accept()`;
- `done_tx` being dropped is signalled by connecting once to
  `127.0.0.1:<move_port>` and closing immediately; the accept loop sees the
  stop flag on its next iteration and returns. The throwaway connection is
  recognised by its peer being loopback *and* the stop flag being set, so it
  is never negotiated.

The `MAX_SESSIONS` back-off (`:248`) becomes a condvar the session threads
notify on exit instead of a 10 ms poll.

This is self-contained and its benefit is visible in §1's *wait* phase: the
time between the C-MOVE-RQ and the first instance drops by up to 10 ms, and by
10 ms per instance against a one-association-per-sub-operation PACS.

## 5. One shared C-MOVE listener

Needed for correctness before §6 touches C-MOVE at all: today two concurrent
WADO-RS retrieves against a `retrieve_method = "c_move"` backend fail the
second one's bind.

A `CMoveListener` owned by the `Backend::Dimse` arm, bound once on first use
and kept for the process's life:

- `register(scope) -> MoveTicket` allocates a message ID, unique among the
  moves in flight, and a channel for that move's instances. The ID is what
  `do_cmove_streaming` sends in the C-MOVE-RQ instead of the hardcoded `1`
  (`backend/dimse.rs:743`).
- Each sub-operation's C-STORE-RQ command is parsed for Move Originator
  Message ID (0000,1031) — `parse_c_store_rq_command` (`scu/encode.rs`) is
  extended to return it — and the instance goes to that ticket's channel.
- No tag, one move in flight: that move gets it, logged once at `debug`. No
  tag, several in flight: the instance is refused with a C-STORE-RSP status of
  0xA700 and the move it cannot be attributed to ends in
  `SubOperationsFailed`; a `warn` names the PACS. Decision 6.
- A ticket dropped before its move ends (consumer gone) makes further
  instances for it refused, which is what the `stop` flag does today.
- The session pool, `MAX_SESSIONS` and the visitor mutex move onto the shared
  listener. The mutex now serialises across *moves*, so the per-move channel
  send must not happen under it: the listener sends into the ticket's channel
  and that is where blocking happens, per move.

The listener binds at backend construction when `retrieve_method` resolves to
C-MOVE, so a port already in use is a startup error with a clear message
instead of a failed retrieve hours later.

## 6. Parallel retrieve associations

The change §1 exists to measure.

### 6.1 Configuration

On `DimseClientConfig`, mirroring the DICOMweb backend's pair:

- `parallel_retrieve_threshold: Option<usize>` — the smallest instance count
  in a retrieve scope that is worth splitting. Absent (the default) keeps
  today's single association, so nothing changes on upgrade (decision 3).
- `retrieve_associations: usize`, serde default 4, ignored when the threshold
  is absent. Clamped to at least 1.

Same plumbing list as §2.

### 6.2 Path

In `cget_retrieve` (`backend/dimse.rs:386`), before the existing single-request
call, when the threshold is set and C-FIND is enabled
(`cfg.service_enabled(DimseService::CFind)`):

1. One `inventory()` C-FIND for the scope. It is already written and returns
   series UID, SOP instance UID and SOP class UID per instance. Under the
   threshold — or the C-FIND fails — fall through to today's path unchanged.
   A failed inventory must never fail the retrieve.
2. Group by series, then distribute the series over `retrieve_associations`
   workers by instance count, splitting a series that is larger than its share
   into UID lists. Each worker gets a `Vec<CGetRequest>`, which
   `do_cget_requests` already issues in turn on one association.
3. Each worker takes a permit from the new retrieve pool (decision 5), opens
   its own C-GET association proposing the same `base_contexts`, and forwards
   into the shared `tx`. `run_cget` and `do_cget_requests` need no change.
4. Workers are started lazily, as plan 22's push workers are: the first one
   always, another only when the channel is full and fewer than N are running.
   A small study that slipped past the threshold still opens one association.
5. An *extra* worker whose association is refused sets a shared `AtomicBool`
   that stops further extras for this retrieve and logs one `info`; the
   remaining workers carry on. The *first* worker failing fails the retrieve,
   as today.

### 6.3 What has to become shareable

- `delivered: RefCell<HashSet<String>>` (`backend/dimse.rs:389`) →
  `Mutex<HashSet<String>>`. `LearnedClasses` is already `Mutex`-guarded
  (`backend/learned.rs:96`), so `learned.needed()` from several workers is fine.
- Recovery (`recover`, `:505`) runs **after** every worker has finished, once,
  with the union of the failed counts and the shared `delivered` set. It keeps
  its own association; the inventory it would take is the one already fetched
  in 6.2, so recovery after a parallel retrieve costs no extra C-FIND.
- `forward` in `retrieve` (`:193`) is called from several threads, so the
  closure becomes `Fn` + `Send` + `Sync` over the `Sender` and the budget.
  Both are already shareable.

### 6.4 The permit held for the whole transfer

Decision 5: retrieves take their permits from a new `FairPool` sized by
`retrieve_associations × a small factor` (or an explicit
`max_retrieve_connections`), while `find`, `store`, `store_batch` and `echo`
keep using the `max_connections` semaphore. A study download paced by a slow
HTTP client then cannot occupy every slot and leave QIDO C-FINDs queueing for
`acquire_timeout_secs` (300).

`FairPool::lease` (`limits.rs:191`) gives the fair-share behaviour the
DICOMweb retrieve pool already relies on: one lease per retrieve, so a
1000-instance retrieve does not monopolise the pool against a retrieve that
starts mid-transfer.

### 6.5 C-MOVE

With §5 in place a C-MOVE retrieve can be split the same way: N C-MOVE-RQs,
each with its own message ID and ticket, over N associations. Do this **after**
C-GET is measured and working — a PACS is more likely to serialise concurrent
moves than concurrent gets, and the payoff may not be there.

## 7. Streaming STOW-RS into the backend

Independent of §1–§6 and implementable alone.

`dicomweb/server/stow/handlers.rs:123` parses the whole multipart body into
`Vec<StowInstance>` before `store_batch` sees any of it: no overlap between
upload and store, and a multi-GB STOW is a multi-GB allocation.

- `parse_instances` becomes a `Stream<Item = Result<StowInstance>>` rather than
  a function returning a `Vec`. The multipart parser already reads
  incrementally; only the collection is eager.
- `BackendTrait` gains `store_stream(stream, token) -> impl Stream<Item = (String, Result<()>)>`,
  with a default implementation that batches in chunks for the archive and
  DICOMweb backends, so only the DIMSE backend's implementation is new.
- The DIMSE implementation is plan 22's worker pool over a bounded queue,
  which `push.rs` already has in `run_worker` — reuse it rather than writing a
  second one. `negotiate_sop_pairs` runs once, on the first instance, as it
  does there.
- The handler builds its `succeeded` / `failed` lists from the outcome stream
  and keeps the same response shape. The same `ReadAheadBudget` bounds what is
  held between parsing and storing.

`meter.add_receive` currently times the whole parse; with streaming it becomes
the upload phase of §1, overlapping the *send* phase.

## Out of scope

- **Pooling associations across operations.** Every QIDO-RS search opens and
  releases its own association (`backend/dimse.rs:118`), so a viewer's
  study → series → instances walk costs three handshakes. Worth doing, but it
  needs an idle-association reaper and a story for a PACS that closes idle
  associations; §1's *associate* phase will say whether it is worth it.
- **Streaming a multipart part before the instance is complete.**
  `collect_pdata` concatenates every PDV into one `Vec` before the part is
  emitted, because the part carries `Content-Length`
  (`dicomweb/server/wado/handlers.rs:54`). Only matters for RT Dose-sized
  objects, and `Content-Length` on a part is worth keeping for clients.
- **The copies per received byte.** Three, between the kernel and hyper, two of
  them inside `dicom-ul` (`PDataValue.data: Vec<u8>`), plus an 8 KiB
  `BufReader` allocated per PDU read in `read_pdu_from_wire`. Fixing it means
  patching `dicom-ul`.
- **Asynchronous operations window.** `dicom-ul` has no support for it;
  parallel associations (§6) are the achievable form of the same win.
- **`collect_pdata`'s `Vec::new()` growth** (`scu/cget.rs:98`) — reserving from
  the previous instance's size is a micro-optimisation; revisit if §1 shows
  *stream* dominated by allocation.

## Steps

1. `perf.rs`: generalise `ArchivePhases` → `BackendPhases`, add the DIMSE
   phases, the `dimse` flag, the blocking `BackendRequest` helpers and the
   `RequestKind` variants; `AssocRecord.purpose`. DTOs in `snapshot.rs`. Unit
   tests.
2. `backend/dimse.rs`: take a `BackendPhases` in each operation, wrap the spans,
   open a `BackendRequest` per operation, build an `AssocMeter::outbound` per
   association, `handoff()` before each send.
3. Dashboard and `doc/manual/07_performance_tab.md` for the DIMSE split and the
   association purpose.
4. §2 max PDU: config field and plumbing, all ten establishers, the C-MOVE
   listener, DCS corrections.
5. §3 channel depth (two constants).
6. §4 accept loop.
7. §5 shared C-MOVE listener, including the message-ID allocation and the
   0000,1031 parse.
8. §6 config fields, inventory-driven split, worker pool, retrieve pool,
   `delivered` and recovery under parallelism.
9. §7 streaming STOW-RS.

Steps 4–6 are independent of each other and of 1–3; 7 must precede 8 for
C-MOVE.

## Tests

- `perf.rs`: DIMSE phases union-count across parallel associations; a
  `BackendRequest` for a DIMSE kind files a row with the right kind and status
  rendering; `purpose` survives the DTO round trip.
- `scu/tests.rs` (existing mock-PACS style):
  - a C-GET whose consumer is slow shows the wait as delivery, **not** as
    *stream* — the regression test for §1.2;
  - the negotiated maximum PDU length is what the config says, on all of
    C-ECHO, C-FIND, C-GET, C-MOVE and C-STORE associations, and on the
    sub-operation listener (§2);
  - the C-MOVE listener serves a connection arriving immediately after the
    C-MOVE-RQ without a 10 ms delay (§4) — assert an upper bound generous
    enough not to be flaky, e.g. under 5 ms;
  - two concurrent C-MOVE retrieves both complete and each receives only its
    own instances, routed by 0000,1031 (§5);
  - a PACS omitting 0000,1031 with one move in flight still works; with two,
    the instance is refused and the move reports failed sub-operations (§5).
- `backend/dimse.rs`:
  - below the threshold, or with the threshold absent, exactly one association
    is opened (§6.1);
  - above it, a 3-series scope with `retrieve_associations = 3` opens three,
    every instance arrives exactly once, and the inventory C-FIND is issued
    once;
  - a series larger than its share is split into UID lists and a PACS that
    refuses a list falls back per instance (the existing `per_instance` path);
  - an extra association refused still completes the retrieve over the
    remaining ones; the first one refused fails it;
  - failed sub-operations across two workers trigger **one** recovery pass that
    reuses the inventory and asks for no already-delivered instance;
  - retrieves and queries draw from different pools: with the retrieve pool
    exhausted, a `find` still gets its permit (§6.4).
- `stow/handlers.rs`: a two-instance STOW is stored before the body ends
  (drive the body with a channel and assert the first C-STORE happens while the
  second part is still unsent); the response shape is unchanged; a failing
  instance fails only itself.

## Verification

- `cargo test`, `cargo clippy --all-targets` adds no warnings.
- Against the archive instance used as a DIMSE PACS, with a scratch instance
  configured as DICOMweb frontend → DIMSE backend:
  - `curl` a study retrieve before and after §2: the *stream* phase and the
    wall clock, with PDU size the only change;
  - the same retrieve with §6 off and on at `retrieve_associations = 4`: four
    rows in the operation detail waterfall, overlapping; wall clock against
    the single-association baseline; instance count identical;
  - two concurrent study retrieves with `retrieve_method = "c_move"`: both
    succeed (they cannot today), and neither receives the other's instances;
  - a retrieve paced by a slow client (`curl --limit-rate`) running while a
    QIDO-RS search is issued: the search is answered promptly (§6.4), and the
    retrieve's time shows as delivery, not as backend;
  - `storescu`-sized STOW-RS of a large series after §7: memory stays flat
    (watch RSS) and the first C-STORE leaves before the upload finishes.
- The Performance tab's Associations table tells backend associations from
  move-destination ones, and the DIMSE split's figures add up plausibly
  against the client's wall clock.
