# Plan 22 — Parallel C-STORE associations and progress for C-MOVE

> *Status: proposed 2026-09-18 on `improve-gateway-performance`. Decisions taken:
> a global default plus an optional per-destination override; a default of 5
> associations; a destination that refuses extra associations is logged once at
> info and the move continues over the first association; the gateway's own
> C-MOVE C-STORE listener is made concurrent in the same change.
> Implemented 2026-09-18 on `improve-gateway-performance` (uncommitted),
> sections 1–5 and the tests; `cargo test` green, clippy adds no warnings.
> Verification steps 2–4 (dcmtk end-to-end, Performance tab, throughput) not
> yet run. Deviations: the last worker to exit closes the queue and fails what
> is still in it (dropping the receiver alone would lose queued instances and
> leave the driver waiting); the feeder and the driver are two futures under
> `join!` instead of one `select!`, because `InstanceStream::next` is not
> cancel-safe; the archive answers classes and count with one `GROUP BY`
> query; the driver also waits for established associations to be released.*

## Motivation

Right now a C-MOVE to the gateway sends all its C-STORE sub-operations one at a time over a single outbound association (`max_connections: 1` in `cmove.rs:104` and the serial loop in `deliver_stream`, `push.rs:383`). The requestor also gets no progress: `execute_push` is called with a no-op `on_progress` (`cmove.rs:137`), so no pending C-MOVE-RSP (0xFF00) is ever sent. The DICOM conformance statement already says pending responses are sent (`05_2_dimse_services.md:116`).

This change has three parts:
1. The gateway delivers each C-MOVE over up to N parallel C-STORE associations. N defaults to 5.
2. The requestor gets pending C-MOVE-RSPs with real counts, including remaining sub-operations where the backend can count them.
3. The gateway's own temporary C-MOVE C-STORE listener (backend `retrieve_method = "c_move"`) serves several incoming associations at once.

## 1. Configuration

`src/config.rs`
- `ScpConfig`: add `cmove_associations: usize` (serde default `5`, added to `Default`). This is the default for every C-MOVE destination, including `RET<port>` auto-routing.
- `MoveDestinationConfig`: add `max_associations: Option<usize>`, which overrides the global value for that destination.
- A small helper, e.g. `fn cmove_associations(scp: &ScpConfig, dest: &MoveDestinationConfig) -> usize`, which clamps to at least 1 so that `0` behaves as `1`.
- Parse tests next to the existing `[frontend.scp]` tests (~line 1587): the default is 5, the override wins, and 0 becomes 1.

Editors and docs, one field each, following the pattern of the fields already there:
- `src/config_edit/draft.rs`: `MoveDestEdit` (line 161, load at 548, save at 815) and the SCP section draft.
- `src/admin/config_page.rs` / `src/admin/form.rs` and `src/bin/config_gui/render.rs`.
- `config.toml` (commented example), `doc/manual/03_configuration_reference.md` (`[[move_destinations]]` table and `[frontend.scp]` table), and `doc/dcs/05_2_dimse_services.md` lines 26 and 116.

## 2. Parallel delivery in `push.rs`

`src/push.rs`. This is the only path that uses `PushDelivery::DimseCStore`, and C-MOVE is its only caller. SEND-RS uses `StowRs` and does not change.

- `PushDelivery::DimseCStore` gets `associations: usize`. `cmove.rs` fills it from the helper above.
- `push_dimse_streaming` keeps what it does today up to the point of connecting: it waits for the first instance, then runs `negotiate_sop_pairs` once and shares the result as `Arc<Vec<(String, String)>>`. It then switches to a worker pool:
  - **Work queue:** a bounded `tokio::sync::mpsc` channel with capacity N. Its `Receiver` sits in `Arc<std::sync::Mutex<_>>`, owned only by the workers, and each worker pulls with `blocking_recv()`. When every worker has exited, the receiver is dropped and the driver's `send` fails. That is how the driver notices that no association is left. No new crate is needed.
  - **Workers:** each worker runs in `spawn_blocking` and owns clones of `cfg`, `gateway`, `meter`, the dest strings, the token and the move originator. A worker **establishes its association before taking an instance from the queue**, so a failed or slow extra association never holds an instance. It then loops `blocking_recv()` → `push_dimse_one(...)` with its own `msg_id` counter, and releases the association when the queue closes. The TLS and plain paths share one generic `run_worker<S>` function, just as `deliver_stream` does today, and `deliver_stream` is replaced by it. Supplementary associations (`store_supplementary`) stay inline in the worker and do not change.
  - `push_dimse_one` no longer changes `SendResult` or calls `on_progress` itself. It returns an outcome (`Completed { .. } | Failed { sop }`) that the worker sends on an unbounded `mpsc` channel to the driver. The meter calls and `gateway.push_outgoing` stay in the worker; both are already thread-safe.
  - If a C-STORE fails at the transport level (not a DIMSE status), the worker reports that instance as failed and exits, so the other workers carry on.
- **Driver** (the async task that runs `execute_push`): a `tokio::select!` loop that
  - applies each outcome to `result` and calls `on_progress(result.clone())` (this is what sends pending C-MOVE-RSPs, section 3);
  - feeds instances from `InstanceStream` into the work queue. Retrieve errors go into a separate local counter that is added into `result.failed`, which avoids a borrow clash inside `select!`;
  - **starts workers lazily:** the primary worker starts with the first instance. Another starts only when the queue is full (`tx.capacity() == 0`), fewer than N are running, and extras have not been turned off for this move. A 1-instance move therefore still opens exactly one association;
  - counts instances dispatched vs. outcomes received and finishes once the stream is exhausted and every dispatched instance has an outcome. It does **not** wait for idle extra workers that are still stuck in association setup. Those time out or connect, find the queue closed, and release on their own.
  - If `send` into the queue fails because no worker is left, that instance and every remaining one count as failed, which is what happens today when the association fails.
- **Refused extra associations:** the primary association failing is logged at `warn` and fails the move, as it does today. An *extra* association failing sets a shared `AtomicBool` that stops more extras for this move. It logs **one `info` per destination for the process lifetime** ("destination X does not accept additional associations; continuing with fewer"), tracked in a `static OnceLock<Mutex<HashSet<String>>>` keyed by `dest_aet@dest_addr`. Repeats go to `debug`. Later moves still try extras, so a destination that was only busy at the time is not locked out for good.

## 3. Progress (pending C-MOVE-RSPs)

`src/dimse/scp/cmove.rs`
- Replace the `|_| {}` callback with one that sends `build_cmove_rsp_command(.., STATUS_PENDING, remaining, completed, failed, warning)` through `tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp)))`. This is the same pattern as C-GET (`cget.rs:162`), with one pending response per finished sub-operation. The closure borrows `assoc` mutably, and that borrow ends when `execute_push` returns, before the final response goes out.
- If sending a pending response fails (the requestor has gone away), log once and stop sending more. The final send then fails, and the handler aborts the association as it already does.

**Real "remaining" count:** `SendResult.remaining` is exact today only at IMAGE level. The DICOMweb and archive backends can already list the instances in scope cheaply for `list_sop_classes`, so that call should also report how many there are.
- `src/backend.rs:169`: change `list_sop_classes` to return `Result<Option<ScopeInventory>>`, where `ScopeInventory { sop_classes: Vec<String>, instances: usize }`. Update the DICOMweb version (`dicomweb.rs:80`, where `instances.len()` is already available), the archive version (`archive.rs:156` plus a `COUNT(*)` next to the `DISTINCT` query in `retrieve.rs:59`), and the Dimse/Test versions (still `None`).
- `negotiate_sop_pairs` returns the total next to the pairs. `push_dimse_streaming` sets `result.remaining = total` when it is known, and every outcome decrements it with saturating subtraction. When the total is unknown (DIMSE backend), `remaining` stays 0, as it is for C-GET today.

## 4. Overlap-aware delivery timing

`src/perf.rs`: `OpMeter::delivery` adds up durations, so N parallel C-STOREs would report up to N× the wall time. Make delivery time a union, in the same way `open_span`/`close_span` already does for archive phases (`OpenSpans`, line 563). Add a `delivery_open: OpenSpans`, open a span in `delivery()`/`delivery_async()`, and on the last close add the covered wall time minus the streamed reads made meanwhile. For sequential callers a union equals a sum, so nothing else changes. Add a unit test: two overlapping `delivery` calls on two threads count wall time, not the sum.

## 5. Concurrent listener for the gateway's own C-MOVE SCU

`src/dimse/scu/cmove.rs`, `run_cmove_scp` (line 209):
- Put the accept loop inside a `std::thread::scope`, with each accepted association served by `handle_store_association` on a scoped thread.
- Share `on_instance` as `Mutex<&mut (dyn FnMut(CGetResult) -> bool + Send)>`. Holding the lock while the callback runs keeps today's backpressure: a slow consumer still throttles every sender through C-STORE-RSP timing. `on_instance` returning `false` sets a shared `AtomicBool stop`. Sessions check it and drop their association, and the accept loop exits.
- When `done_rx` signals, stop accepting, then join the sessions still running (the scope does this) before `execute_cmove_with` returns, so no instance is lost.
- Cap concurrent sessions (e.g. 16). An association arriving beyond the cap waits in the TCP backlog until a session ends.
- Update the module doc comment ("handles that by…") to mention concurrent associations.

## Tests

- **push.rs** (reuse `start_cstore_dest(associations)`, `stream_backend`, `dest_cfg`, `ct_instance`):
  - *Parallel:* N=3, a destination that counts concurrently open associations and delays each C-STORE-RSP by ~50 ms, 12 instances. Check completed=12, more than 1 association was open at the same time, and at most 3 were.
  - *Lazy:* N=5 with a 1-instance retrieve opens exactly one association.
  - *Extra refused:* the destination accepts the first association and rejects later ones. All instances are still delivered over the first association, with failed=0.
  - *Primary refused:* nothing is listening, so every instance counts as failed, as today.
  - *Progress:* the `on_progress` calls add up to the final counters, and `remaining` counts down from a known total (a Test backend that returns an inventory).
  - Existing tests keep passing: `dimse_delivery_streams_instances_as_they_arrive`, `dimse_delivery_empty_retrieve_never_connects`, `an_instance_outside_the_negotiated_set_goes_over_a_supplementary_association`.
- **handler.rs** C-MOVE tests: extend `run_cmove_scu` (`handler.rs:958`) to collect the pending responses. New test: 3 instances give 3 pending responses whose `completed` goes up, then a final Success. The existing `cmove_handler_*` tests keep passing.
- **scu/cmove.rs**: two C-STORE SCU threads connect at the same time. Both are served, the second does not wait for the first to be released, and `on_instance` sees every instance.
- **config.rs**: parse tests from section 1.

## Verification

1. `cargo test` (the whole suite) and `cargo clippy --all-targets`.
2. Manual end-to-end with dcmtk: start the gateway with a DICOMweb or archive backend, `storescp --fork -od out 11113` as destination, then `movescu -v --port 11113 -aem RET11113 -k QueryRetrieveLevel=STUDY -k StudyInstanceUID=<uid> <gw> 11112`.
   - `-v` output shows pending responses whose Completed goes up and Remaining goes down.
   - With `--fork`, the `storescp` log shows several associations open at the same time.
   - Run it again against `storescp` without `--fork` (serial): all instances still arrive, and the gateway logs the single info line.
3. Performance tab: the delivery time for a parallel C-MOVE is no longer than the wall time.
4. Rerun the existing C-MOVE performance test from the recent `chore: performance tests` commits with `cmove_associations = 1` and `= 5` to measure the throughput gain.
