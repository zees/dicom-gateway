# Plan 20 — Performance measurements and the "Performance" dashboard tab

> *Status: implemented 2026-09-13 on `add-browser-ui`, uncommitted. Steps 1–6
> done; `cargo test` green, clippy adds no warnings. Verified against a scratch
> archive instance with `echoscu`/`storescu`/`findscu`/`getscu` and `curl`.*

## Scope

Measure how long the gateway takes to serve a request, end to end, and show
it in the browser admin dashboard (plan 19) under a new **Performance** tab.

- **Gateway mode:** a request enters one frontend, is relayed to the backend
  and answered — e.g. C-FIND → QIDO-RS → C-FIND-RSPs, or WADO-RS → C-GET.
- **Archive mode:** a request is served from, or stored into, the local archive.

Decisions taken with Christof before writing:

| # | Question | Decision |
|---|---|---|
| 1 | Unit of measurement | **Both**: per operation (request → final response) *and* per association (A-ASSOCIATE → release/abort) |
| 2 | Total only or broken down | Total **plus** backend wait, delivery time, time to first result; gateway overhead is the remainder |
| 3 | Size normalisation | Instance count and bytes per operation; instances/s and MB/s shown beside latency |
| 4 | When an HTTP request is "closed" | When the **last body byte** has been handed to the connection, not when headers go out |
| 5 | Failures | Recorded with their outcome; percentiles cover success + warning only, failures and aborts are counted separately |
| 6 | Retention | In memory: last 1000 operations, last 500 associations, per-kind aggregates since start and over the last 5 minutes; lost on restart |
| 7 | Tab content | Summary table per operation kind, association summary, latency-over-time chart, recent operations with breakdown, recent associations, protocol filter |
| 8 | Wire/TUI | DTOs live in `dicom_gateway::snapshot` but are **not** part of `Snapshot`; served by `GET /api/perf`. `PROTOCOL_VERSION` unchanged |
| 9 | Switch | Always on, no configuration |
| 10 | Process | Write this plan, then build it directly |

Out of scope: persistence across restarts, the attach TUI, C-CANCEL (the SCP
does not implement it, so there is no "cancelled" outcome), outbound backend
calls made on the gateway's own account (FHIR backend push, subscription
delivery, reconcile).

## What "one operation" means

The clock starts when the request starts arriving and stops when the last
response byte has left. Every operation records:

| Field | Meaning |
|---|---|
| `total` | start → close |
| `receive` | time spent *receiving* the request payload (C-STORE dataset PDUs, STOW-RS multipart body) |
| `backend` | time the operation spent **waiting on the backend** (QIDO/WADO/STOW client, SCU association, archive query) |
| `delivery` | time spent **writing the response to the requester or destination** (C-FIND-RSP/C-STORE sub-operations, HTTP body frames, C-MOVE/SEND-RS destination) |
| `first` | time to first result: first C-FIND pending response, first delivered instance (C-GET/C-MOVE/SEND-RS), HTTP response headers |
| gateway | `total − receive − backend − delivery` (clamped at 0): decoding, transcoding, encoding, scheduling |
| `instances`, `bytes` | matches / instances moved, payload bytes |
| `outcome` | `success`, `warning`, `failure`, `aborted` (client went away) |
| details | study / series / instance UID the request named (blank keys and wildcards ignored); the distinct SOP classes moved with a count each, named from the standard dictionary; the instance UID when exactly one was moved |

The details exist so the detail dialog can show *what* was slow — a 70 MB RT
Dose next to a 50 kB RT Plan — together with the size per instance. They are
kept per record, not aggregated, and take one short lock per instance moved.

For the **local archive**, backend time is split further, measured inside
its worker threads: `database` (pool connection + query/insert), `files`
(reading or writing instance files) and `thread wait` (how long each blocking
task waited for a worker thread to start). No meter is passed through the
backend interface: `OpMeter::backend` makes its meter a tokio task-local for
the awaited call, and `perf::ArchivePhases::current()` picks it up (and times
nothing outside such a call, e.g. during reconcile). Added to tell apart
disk, SQLite and CPU starvation when some retrieves spike — with every core
busy the split shows the time in `thread wait`. For multi-instance retrieves
files are read ahead while earlier instances are delivered, so the phases can
exceed the backend wait. Delete and C-ECHO are not split.

A fourth part, `resume`, covers the other side of the handoff: the archive's
result is ready, but the operation's async task has not been polled again yet.
An awaited blocking task stamps its end, and the join counts from there. The
retrieve reader stamps the meter (`ArchivePhases::handoff`) before each
channel send and before closing the channel, and `OpMeter::backend` counts
from the stamp (or the start of its wait, or the last pickup counted, whichever
is later) to the end of the wait. Added after a live CT instance showed 2.7 ms
of backend against 0.8 ms of database, files and thread wait. A large
`resume` with little `thread wait` points at busy gateway async workers; both
large at once points at the machine being short of CPU.

Backend time is **wait** time, measured where the operation awaits the backend.
The DICOMweb backend prefetches instances in parallel (plan 08), so a retrieve
whose backend downloads overlap its deliveries correctly shows less backend
time than the sum of the individual downloads — the wait is what the requester
experienced.

### Per operation kind

| Kind | Start | Close | backend | delivery |
|---|---|---|---|---|
| C-ECHO | command PDU | C-ECHO-RSP sent | `backend.echo` | RSP send |
| C-FIND | first PDU of the request | final C-FIND-RSP sent | `backend.find` | each pending RSP + final |
| C-GET | first PDU | final C-GET-RSP sent | `retrieve` + every stream wait | every C-STORE sub-op (send + RSP), pending RSPs |
| C-MOVE | first PDU | final C-MOVE-RSP sent | retrieve waits, SOP-class listing | destination association setup + C-STOREs |
| C-STORE | first PDU | C-STORE-RSP sent | `backend.store` | RSP send |
| QIDO-RS | request headers | last body byte | `backend.find` | body frames |
| WADO-RS | request headers | last body byte | `retrieve` + every stream wait | body frames |
| STOW-RS | request headers | last body byte | `store_batch` | body frames; `receive` = multipart parse |
| DELETE | request headers | last body byte | `backend.delete` | body frames |
| Changes | request headers | last body byte | — | body frames |
| FHIR | request headers | last body byte | — | body frames |
| SEND-RS | POST arrives | background transaction finished | find + retrieve waits | STOW-RS to destination |

SEND-RS answers its POST with 202 immediately; the measured operation is the
transaction, not the POST. Status polls (`GET …/send-requests/{tx}`),
`OPTIONS`, `/capabilities` and `/health` are not recorded. The admin UI's own
requests never pass through the DICOMWeb router.

The DIMSE start is the arrival of the message's first P-DATA PDU. `dicom-ul`
reads a whole PDU before returning, so the first PDU's own transfer is not in
`receive`; for a dataset larger than one PDU that is ≤ 1 max-PDU-length.

### Associations

Recorded when the association ends, from TCP accept: `setup` (accept →
A-ASSOCIATE-AC), `total`, operation count, instances and bytes summed over its
operations, and an outcome: `released`, `peer_aborted`, `aborted` (gateway
aborted on a receive error), `idle_timeout`, `refused` (caller not in
`allowed_callers`), `negotiation_failed`. Associations rejected before
negotiation by the admission limits are not associations and are not recorded
(the log already warns).

## Architecture

```
DIMSE handler ─┐                     ┌─ ring: last 1000 OpRecord
HTTP middleware┼─► OpMeter ─► PerfRecorder ─┼─ ring: last 500 AssocRecord
SEND-RS task ──┘   (atomics)  (one Mutex)   └─ per kind: Windowed<OpStats>
AssocMeter (Drop) ──────────►                  (total + 5 one-minute slots,
                                                log histogram 8/octave)
                              │
             admin GET /api/perf ─► PerfReportDto (JSON) ─► Performance tab
             admin POST /api/perf/reset
```

- **`src/perf.rs`** (binary crate): `OpKind`, `Outcome`, `AssocOutcome`,
  `OpMeter`, `AssocMeter`, `PerfRecorder`, histogram, windows, report.
  `GatewayState` gains `perf: Arc<PerfRecorder>`, so every component that can
  already see the gateway state can record.
- **`OpMeter`** is an `Arc` of atomics: cheap to clone into a response body or
  a spawned task, no lock on the hot path. `backend(fut)`, `delivery(|| …)` and
  `delivery_async(fut)` wrap the await / blocking call they time. `fail()`
  marks a response cut short after its status went out (a truncated WADO-RS
  stream still reads 200), which turns a success into `failure` when recorded.
- **`PerfRecorder`** takes one short mutex per *finished* operation.
- **Histogram:** log-spaced, 8 buckets per octave of microseconds (≈ 9 %
  resolution), 320 `u32` buckets, allocated on first use per kind. Percentiles
  report the bucket's upper bound clamped to the exact maximum, so "p95 = X"
  reads as "95 % finished within X".
- **Windows:** one cumulative `Stats` plus up to five one-minute slots keyed by
  minutes since process start; "last 5 min" merges the live slots.
- **HTTP:** a middleware on the DICOMWeb router classifies the request from
  axum's `MatchedPath` + method, inserts an `OpMeter` into the request
  extensions (handlers pick it up with `Option<Extension<OpMeter>>`), marks
  `first` when the handler returns, and wraps the response body in
  `MeteredBody`, which counts bytes and delivery time between frames and
  records on end-of-stream — or as `aborted` when dropped early.
- **Wire types** (`PerfReportDto` and friends) live in
  `dicom_gateway::snapshot` beside the other observation types, but are not a
  field of `Snapshot`: the tray and the attach TUI keep their protocol.
- **Reset** (`POST /api/perf/reset`) is CSRF-protected like every other
  state-changing admin call and bumps a `generation` so open pages clear their
  cached rows. It is not gated on `allow_control`: it deletes measurements, not
  data, and "reset, then run the benchmark" is the intended workflow.

## Dashboard tab

Polls `/api/perf?since_op_seq=…&since_assoc_seq=…&generation=…` every 2 s while
the tab is visible and not at all otherwise.

1. **Controls row:** window (last 5 min / since start), protocol filter
   (all / DIMSE / DICOMweb / FHIR), operation filter, reset. The operation
   filter is a checkbox menu of every kind measured since start, grouped by
   protocol; the *hidden* kinds are kept in `localStorage`, so a kind that
   appears later is shown until hidden. It scopes the operations summary, the
   chart and the recent-operations table, not the association summary. Added
   after a dicom-browser polling `/changes` once a second buried everything
   else: the table draws the newest 200 rows of what it holds.

   The same menu has a **record** column. Filtering only hides rows the
   gateway still holds, and a chatty kind evicts the others from the shared
   1000-row buffer, so recording itself is configurable:
   `[performance] exclude = ["…"]` names kinds by id (`config::PERF_OPERATIONS`,
   pinned to `OpKind` by a test) and defaults to `["changes"]`. It is edited
   on the config page (Logging → Performance) and in the egui editor, and the
   draft keeps unknown ids so a newer gateway's entries survive a save. An
   unknown id is a startup WARN, never fatal. The tab's record checkbox calls
   `POST /api/perf/recording` and lasts until the next restart — a config save
   restarts the instance and would also discard the measurements. A kind that
   is not recorded costs nothing on the HTTP path (no meter, no wrapped body)
   and still counts towards its DIMSE association's operations.
2. **Operations summary:** one row per kind — backend, OK / warn / failed /
   aborted, p50 / p95 / p99 / max, mean receive / backend / delivery / gateway,
   instances/s, MB/s.
3. **Associations summary:** released / idle / aborted / failed, p50 / p95 /
   max duration, mean setup, mean operations per association.
4. **Latency over time:** scatter of the recent operations, time on x, total
   latency on a log y axis, one colour per protocol (three categorical slots,
   which validate all-pairs), failures drawn hollow. Hover tooltip per point;
   the recent-operations table is the table view.
5. **Recent operations:** time, operation, peer, total, backend, delivery,
   first, instances, size, outcome; click → breakdown dialog with a stacked
   receive / backend / gateway / delivery bar.
6. **Recent associations.**

## Steps

1. `src/perf.rs` with unit tests (histogram quantiles, window expiry, cursor
   and generation handling, association drop recording); DTOs in
   `src/snapshot.rs`; `GatewayState.perf`; `Backend::label()`.
2. DIMSE: `receive_message` returns the first-PDU instant; the association loop
   owns an `AssocMeter` and records every operation; `handle_cfind/cget/cmove/
   cecho` take the meter and return their final status; `execute_push` takes
   the meter (C-MOVE, SEND-RS).
3. HTTP: `dicomweb::server::perf` middleware + `MeteredBody`; QIDO, WADO, STOW,
   DELETE and SEND-RS handlers attribute backend/receive time.
4. Admin: `GET /api/perf`, `POST /api/perf/reset`.
5. Tab markup, script and styles.
6. Tests: middleware classification and body-completion recording through the
   real router; DIMSE C-FIND/C-STORE recording through `handle_connection`.

## Verification

- `cargo test`, `cargo clippy --all-targets`.
- Against a running instance: `findscu`/`getscu`/`storescu` and `curl` QIDO /
  WADO / STOW; confirm the rows appear, totals are plausible against the
  client's own wall-clock, and a WADO-RS aborted with Ctrl-C shows `aborted`.
