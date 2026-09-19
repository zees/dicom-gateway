# Plan 23 — DICOMweb backend detail in the Performance tab

> *Status: implemented 2026-09-19 on `improve-gateway-performance`, uncommitted;
> verified live through a scratch DIMSE → DICOMweb relay. Deviations: the
> parallel path reads each instance inline (`WadoClient::fetch_instance`)
> instead of through a second reader task; per-kind request counts in the
> detail dialog come from the fetched rows, so they show only when no row was
> dropped. Decisions taken with Christof: both parts — a phase split of the
> backend wait (§2) **and** a per-operation list of the backend's HTTP requests
> with a per-request-kind summary (§3–§6).*

## Motivation

With the DIMSE frontend and the DICOMweb backend (or a DICOMweb → DICOMweb
relay), the Performance tab shows the DICOMweb backend as one number: how long
the operation waited on it. The local archive gets a database / files / thread
wait / resume split (plan 20, `perf::ArchivePhases`); the DICOMweb backend gets
nothing. A slow C-MOVE does not tell apart:

- waiting for a connection from `retrieve_pool` (`max_parallel_connections`),
- the server taking long to answer (response headers),
- the download itself (bandwidth),
- 503 / 429 back-off pauses (`dicomweb::client::retry`),
- decoding a large QIDO-RS JSON answer,

and it does not say how many HTTP requests the operation caused — one WADO-RS
series request, or a QIDO-RS listing plus N instance GETs on the parallel path
— nor which of them was slow.

## Decisions

| # | Question | Decision |
|---|---|---|
| 1 | What to add | A phase split of the backend wait **and** a list of the backend's HTTP requests per operation, plus a summary per request kind |
| 2 | How the backend finds the operation | As the archive does: the task-local meter set by `OpMeter::backend`. No meter through the `BackendTrait` interface. Carried explicitly into the tasks the DICOMweb backend spawns (§1) |
| 3 | Phase semantics | Same as the archive: wall time during which at least one request is in that phase, so parallel downloads are not counted twice; phases may add up to more than the backend wait |
| 4 | Request rows kept per operation | At most 50, ranked failed / retried first, then slowest. The count of all requests is always exact |
| 5 | How rows reach the page | On demand, `GET /api/perf/ops/{seq}/requests` when the detail dialog opens. The 2 s poll carries only phases and counters |
| 6 | Memory bound | Rows for at most 20 000 requests across all held operations; the oldest operations lose their rows first and keep their phases and counters |
| 7 | Privacy | Request paths and queries are redacted with the same allow-list as the frontend request log (`request_log::QUERY_VALUES`): a patient's name in a QIDO-RS query shows as the parameter name only |
| 8 | Requests made outside an operation | Not recorded (as in plan 20: the gateway's own calls are out of scope) |
| 9 | Retention / wire | In memory, lost on reset and restart; DTOs in `dicom_gateway::snapshot`, `PROTOCOL_VERSION` unchanged |

## 1. Getting the operation's meter into the DICOMweb backend

`OpMeter::backend` puts its meter in the task-local `BACKEND_METER` while the
backend call runs, and `ArchivePhases::current()` reads it. The archive works
in `spawn_blocking` tasks it starts from inside that scope, and carries the
meter over itself. The DICOMweb backend loses it in three places:

1. **Parallel retrieve downloads** — `backend::dicomweb::retrieve_series_parallel`
   runs every instance GET in its own `tokio::spawn`.
2. **WADO-RS stream reader** — `WadoClient::retrieve_stream` reads the
   multipart body in a `tokio::spawn`ed task that outlives the backend call.
3. **C-MOVE / SEND-RS SOP-class listing** — `push::push_dimse_streaming` polls
   `list_scopes(…)` from a `poll_fn` beside the first `stream.next()`, i.e.
   **outside** `meter.backend`, so the QIDO-RS listing it starts runs without
   a meter. Only its remainder is later awaited inside `meter.backend`.

Added to `src/perf.rs`:

- `OpMeter::scoped(fut)` — makes the meter current for `fut` **without**
  counting the wait as backend time. Used for (3): `list_scopes` is wrapped in
  it where `push_dimse_streaming` builds the listing.
- `perf::carry(fut)` — captures the current meter now, returns a future that
  runs `fut` with it current. Used at the two `tokio::spawn` sites (1) and (2).
  Outside a metered call it captures nothing and the future runs untimed.

The shared instance listing (`InstanceListings`) runs in whichever caller
polls it first, so an overlapping listing is timed for the operation that
started it. Within one C-MOVE both callers are the same operation; across
operations the second one still waits, and that wait is in its backend time,
but it has no phases or request row for it.

### Handoff

The WADO-RS reader and the parallel download tasks hand results over through a
channel, like the archive's retrieve reader. They call the handoff before each
`tx.send` and when they end, so `resume` (result ready, operation not yet
scheduled to pick it up) is measured for the DICOMweb backend too. The
`handoff` is moved from `ArchivePhases` to a backend-neutral place (a free
function `perf::handoff()` or a method on a shared handle); both backends write
the same meter field.

## 2. Phases

Each phase is a span kind on the meter, counted with the existing
`OpenSpans` union logic. `Phase` today has `Db`, `File`, `Queue`; the plan
turns the per-phase fields of `MeterInner` into an array indexed by `Phase`
before adding six more, so `open_span` / `close_span` stay one code path.

| Phase | Opens → closes | Where | Reads as |
|---|---|---|---|
| **connection wait** | parallel download task asks `lease.acquire()` → permit granted | `retrieve_series_parallel` | `max_parallel_connections` too low, or other retrieves hold the pool |
| **server** | an attempt is sent (for STOW-RS: its last body byte is handed over) → response headers | `retry::send_retrying`, `StowClient::store_instance`, `echo_dicomweb` | backend processing + network round trip (+ TCP/TLS setup on a new connection; reqwest does not report that apart) |
| **upload** | STOW-RS request sent → last body chunk polled | `StowClient::store_instance`, by wrapping the body stream | bandwidth to the backend |
| **download** | awaiting the next body chunk | QIDO: `resp.bytes()`; WADO: `stream.next()` in the reader | bandwidth from the backend. **Not** while the reader waits in `ReadAheadBudget::admit` or `tx.send` — that is the consumer being slower, i.e. delivery |
| **decode** | QIDO-RS body bytes → `InMemDicomObject`s | `QidoClient::get_qido_results`, which reads `resp.bytes()` and then parses, instead of `resp.json()` | CPU cost of a large C-FIND answer |
| **retry pause** | back-off sleep after 503 / 429 | `retry::send_retrying` | the backend is shedding load |
| **resume** | existing field, see §1 Handoff | | the gateway's async workers are busy |

Counters on the meter (atomics): `requests`, `retries`, `bytes_in` (response
bodies), `bytes_out` (STOW-RS bodies). A `relayed: AtomicBool`, set by the
first request timed, marks the record as carrying DICOMweb phases — the
counterpart of `phased` for the archive.

The **server** phase of a STOW-RS starts at the end of the upload, so a large
instance on a slow link shows as upload, not as a slow server.

## 3. Timing one backend request

A `perf::BackendRequest` guard, one per HTTP request (not per attempt):

- **Created** by the client before the first attempt, from
  `BackendRequest::current(kind, method, url)` — `None` outside an operation,
  and then every call on it is a no-op. `kind` is `qido`, `wado`, `stow` or
  `echo`. The URL is stored relative to `base_url`, redacted (§ Decisions 7),
  truncated to 1 KiB.
- For a parallel download the guard is created **before** the pool acquire,
  so the row shows how long that request queued.
- `send_retrying` takes `Option<&mut BackendRequest>`: it opens / closes the
  server span per attempt, the retry-pause span per sleep, and counts retries.
- Stamped with the final status (or the transport error, one line) and the
  time the headers arrived.
- **Moved** with the response into whatever reads the body — the WADO-RS
  reader task, the QIDO JSON read — which count body bytes and open the
  download span around each chunk wait.
- **Finished on drop**, like `AssocMeter`, so a reader ending on a stream
  error, a dropped receiver or a cancelled operation still files it (outcome
  `aborted` if the body was not read to the end).

On finish it adds a compact **sample** to the meter (kind, outcome, retries,
time to headers, total, bytes; ≈ 40 bytes) and offers a **row** (§4).

## 4. Recording and retention

Per operation, in `MeterInner` (one short lock per finished request, as
`OpMeter::instance` already takes per instance):

- **samples**: every request, up to 20 000 per operation; beyond that only the
  counters grow. Consumed by the per-kind summary when the operation is filed.
- **rows**: the 50 highest-ranked requests — failed or retried first, then by
  total duration — kept in a small min-heap; `rows_dropped` counts the rest.
  Each row: kind, method, redacted path, status or error, retries, and on the
  operation's clock: queued at, sent at, headers at, done at; bytes in / out.

`OpRecord` gains:

- `dicomweb: Option<DicomWebTiming>` — the seven phases and four counters,
  present when `relayed` was set.
- `requests: Option<Box<RequestRows>>` — rows and `rows_dropped`.

`PerfRecorder`:

- `request_stats: HashMap<RequestKind, Windowed<RequestStats>>`, fed from the
  samples in `record_op`, into the minute the operation finished. Excluded
  operation kinds file nothing, so their requests are not summarised either.
  `RequestStats`: count, failed, aborted, retried, histograms of time to
  headers and of total, max of each, bytes in / out, and the summed download
  time for MB/s. Implements `Merge`.
- A running total of held rows. When a filed operation brings it over 20 000,
  rows of the oldest held operations are dropped (`requests` set to `None`,
  `rows_evicted = true`) until it fits. Dropping an operation from the
  1000-record ring releases its rows too.
- `reset()` clears all of it.

## 5. Wire types and endpoint

`src/snapshot.rs`:

- `DicomWebPhasesDto { pool_us, server_us, upload_us, download_us, decode_us,
  retry_us, resume_us, requests, retries, bytes_in, bytes_out }`.
- `OpRecordDto`: `dicomweb: Option<DicomWebPhasesDto>`, and
  `request_rows: u32` (rows held; 0 when none or evicted) plus
  `rows_evicted: bool`, so the dialog knows whether to fetch.
- `OpStatsDto`: `dicomweb: Option<DicomWebMeansDto>` — mean of each phase and
  of `requests` over the completed operations that carried DICOMweb phases.
- `PerfReportDto`: `request_summary: Vec<RequestSummaryDto>`, one per request
  kind seen, with `recent` / `total` `RequestStatsDto { count, failed,
  aborted, retried, p50_headers_us, p95_headers_us, p50_us, p95_us, max_us,
  bytes_in, bytes_out, download_us }`.
- `BackendRequestDto` for the rows and `OpRequestsDto { requests, rows_dropped,
  rows_evicted, rows }` for the endpoint.

`src/admin/server.rs`: `GET /api/perf/ops/{seq}/requests?generation=…` →
`OpRequestsDto`; 404 when the operation is no longer held or the generation
has changed. Same authentication as `/api/perf`; read-only, so no CSRF.

## 6. Dashboard

`src/admin/assets/app.js`, `index.html`, `style.css`:

- **Operations summary and recent operations, Backend cell**: with DICOMweb
  phases, a second line like the archive's, listing only the non-zero parts:
  `server 42 ms · download 310 ms · wait 12 ms · retry 1.1 s`. Title text
  explains each. `backendCell` takes either split.
- **Backend requests summary**: a new table under the association summary,
  shown when any request kind has been recorded: kind, requests, failed /
  aborted, retried, p50 / p95 time to headers, p50 / p95 total, max, MB/s
  while downloading (bytes in ÷ download time), MB sent. Follows the window
  control (last 5 min / since start); the protocol and operation filters do
  not apply — it is the backend's view.
- **Operation details**:
  - rows *Backend requests* (`1 QIDO-RS + 212 WADO-RS · 3 retries`) and
    *Downloaded* (`110 MB · 85 MB/s while downloading`);
  - the breakdown gets sub-bars under Backend for connection wait, server,
    upload, download, decode, retry pause, resume (non-zero ones only);
  - a **requests table**, fetched when the dialog opens and `request_rows > 0`:
    a waterfall column on the operation's timeline (queued · server ·
    download segments, so the parallel path's concurrency and pool waits are
    visible), request (kind + redacted path), status, retries, headers after,
    duration, size. Sorted by start. A note when rows were dropped
    (*showing the 50 slowest of 212*) or evicted (*request details no longer
    held*). The waterfall uses the tab's existing categorical colours; read
    the `dataviz` skill before building it.

`doc/manual/07_performance_tab.md`: a *DICOMweb split* section next to
*Archive split* (what each figure means and what a large one points at), the
Backend requests summary, and the requests table in *Operation details*.
Update the Backend row of *Terms used throughout*.

## Out of scope

- **The DIMSE backend.** It has the same gap: its SCU associations to the PACS
  are neither listed as outbound associations nor split. A follow-up can reuse
  `AssocMeter::outbound` (tagged as backend associations, kept apart from the
  move-destination ones) and the phase mechanism of this plan — association
  setup, time to first response, stream.
- Splitting TCP / TLS connection setup out of *server*: needs a custom
  reqwest connector. Revisit if *server* turns out to be dominated by fresh
  connections.
- The STOW-RS requests SEND-RS makes to its **destination** — that is
  delivery, not backend.
- Requests outside an operation, persistence.

## Steps

1. `perf.rs`: `Phase` array refactor (no behaviour change; existing tests
   green), `OpMeter::scoped`, `perf::carry`, neutral handoff.
2. `perf.rs`: DICOMweb phases, counters, `BackendRequest`, samples and rows on
   the meter, `OpRecord` fields, `RequestStats` + windows, row budget,
   report/DTOs in `snapshot.rs`. Unit tests.
3. Client instrumentation: `retry::send_retrying`, `QidoClient` (bytes then
   decode), `WadoClient::retrieve_stream` (guard into the reader, download
   span, handoff), `StowClient` (upload wrapper), `echo_dicomweb`.
4. Backend: `carry` + pool-wait span + guard creation in
   `retrieve_series_parallel`; `scoped` around `list_scopes` in `push::push_dimse_streaming`.
5. Admin endpoint.
6. Dashboard: backend cells, request summary table, detail dialog, waterfall.
7. Manual chapter.

## Tests

- `perf.rs`: overlapping requests count wall time once per phase; the row heap
  keeps failed / retried and the slowest; the row budget evicts oldest first
  and releases rows with the ring; request stats windows expire; reset clears.
- `perf::carry` and `OpMeter::scoped`: a spawned task sees the meter; outside a
  metered call nothing is timed; `scoped` adds no backend time.
- Through wiremock (existing test style in `backend/dicomweb.rs` and
  `client/*`):
  - a parallel series retrieve of N instances with `max_parallel_connections`
    below N files `1 + N` requests, non-zero connection wait, and a download
    total ≤ the operation's elapsed time;
  - a serial WADO-RS with a delayed body shows *download*, a delayed header
    shows *server*;
  - a 503-then-200 QIDO-RS counts one request, one retry, a retry pause;
  - a WADO-RS whose receiver is dropped mid-stream files its row as aborted;
  - a C-MOVE's SOP-class listing (via `execute_push`) is timed — the
    regression test for §1 (3);
  - a QIDO-RS with `PatientName=…` shows the parameter name only.
- Admin: `/api/perf/ops/{seq}/requests` returns rows, and 404 after a reset.

## Verification

- `cargo test`, `cargo clippy --all-targets` adds no warnings.
- A scratch relay instance with the DIMSE frontend and a DICOMweb backend
  pointing at the archive instance's DICOMweb frontend:
  - `findscu` on a broad query: *decode* and *download* plausible against
    the result size;
  - `getscu` / `movescu` of a series above `parallel_retrieve_threshold`,
    with `max_parallel_connections` small: request count = 1 + instances, the
    waterfall shows the pool wait, phases vs. the client's wall clock
    plausible;
  - `storescu` of a large RT Dose: *upload* vs. *server*;
  - the archive instance at a low concurrency limit so it answers 503:
    retries and *retry pause* show, the summary counts them.
- The Recent operations poll payload stays small (no rows in it) with a
  thousand-instance retrieve on record.
