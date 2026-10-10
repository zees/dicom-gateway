# Performance tab

The browser UI's **Performance** tab (see [Browser UI](06_operations.md#browser-ui)) shows how long this instance takes to serve requests, from the moment a request starts arriving until the last byte of the response has left. It answers two questions: *is it slow?* and, if so, *where does the time go* — receiving the request, waiting on the backend, the gateway's own work, or sending the response.

Measurements are kept in memory only and are lost on restart:

- per operation kind, totals **since start** and over the **last 5 minutes**, for all clients and for each [client](#clients) separately;
- the last 200 operations *of each client*, for up to 32 clients, and the last 500 DIMSE associations, one row each.

The tab polls the gateway every 2 seconds while it is open. The gateway records whether or not anyone is watching, so opening the tab late loses nothing.

---

## Controls

| Control | Effect |
|---|---|
| **summaries** | Which window the summary tables cover: *last 5 minutes* or *since start*. The line under the heading says which is active. The chart and the two *Recent* tables are not affected. |
| **protocol** | Show only operations that arrived on one frontend: DIMSE, DICOMweb or FHIR. Choosing DICOMweb or FHIR empties both association tables, because associations exist only in DIMSE. |
| **operations** | A menu listing every operation kind, grouped by protocol, with two checkboxes per kind (see below). |
| **reset** | Discards every measurement of this instance, for everyone viewing it. Use it before running a benchmark. |

The **operations** menu has two columns:

- **show** hides or shows a kind *on this page only*. It costs nothing, is remembered by this browser, and applies to the operations summary, the chart and the recent-operations table — not to the association tables, since hiding C-ECHO does not make the associations that carried one any shorter.
- **record** tells the gateway whether to measure that kind at all. It applies to everyone and lasts until the next restart. Measurements already taken are kept.

Recording is worth switching off for kinds that would otherwise flood the list. Each client's 200-row buffer is shared by all kinds, so a client polling one endpoint once a second pushes out its own other operations, though not other clients' operations. The default for a restart comes from the configuration file:

```toml
[performance]
exclude = ["changes"]   # the default: the changes feed is polled continuously
```

Valid ids: `c_echo`, `c_find`, `c_get`, `c_move`, `c_store`, `qido_studies`, `qido_series`, `qido_instances`, `wado_study`, `wado_series`, `wado_instance`, `wado_metadata`, `wado_bulkdata`, `wado_frames`, `stow`, `delete`, `send_rs`, `changes`, `fhir`. An unknown id is logged as a warning at startup and ignored. A kind listed here is marked *off in config* in the menu. A DIMSE operation that is not recorded still counts towards its association's **Ops**.

---

## Terms used throughout

**Operation.** One request and its complete response. The clock starts when the request starts arriving — the first PDU of a DIMSE message, or the HTTP request headers — and stops when the last response byte has been handed to the connection. For HTTP this means the end of the body, not the moment the status line goes out. SEND-RS is the exception: the gateway answers the POST with `202 Accepted` at once, and the operation measured is the background transfer that follows, until it finishes.

Not recorded: SEND-RS status polls, `OPTIONS`, `/capabilities`, `/health`, and the admin UI's own requests.

**Where the time goes.** Each operation's total is split into four parts, and a fifth for a C-STORE that ran through a [pipeline](11_pipelines.md):

| Part | Meaning |
|---|---|
| **Receive** | Receiving the request's payload: the dataset PDUs of a C-STORE, the multipart body of a STOW-RS. Zero for requests without a payload. |
| **Backend** | Waiting on the backend: the DICOMweb or DIMSE target, or the local archive. This is the time the operation actually *waited*. The DICOMweb backend fetches several instances in parallel, so a retrieve can show less backend time than its individual downloads add up to. Every backend splits this further; see [Archive split](#archive-split), [DICOMweb split](#dicomweb-split) and [DIMSE split](#dimse-split). |
| **Delivery** | Writing the response to the requester — C-FIND responses, C-STORE sub-operations of a C-GET, HTTP body frames — or, for C-MOVE and SEND-RS, sending the instances to the destination. |
| **Script** | Only for a C-STORE to a pipeline's AE title: time in the pipeline's `on_receive` hook, before the C-STORE-RSP, and its `on_stored` hook, after it. `on_stored` does not delay the response, but the association waits for it before the next request, so it is part of the operation's total. It includes waiting for room in the pipeline's emit queue. |
| **Gateway** | What is left: total − receive − backend − delivery − script, clamped at zero. Decoding, transcoding, encoding, and waiting to be scheduled. A STOW-RS is stored as its body arrives, so its receive and backend overlap and its gateway figure reads 0. |

**Operation time.** The sum of the **Total** of all completed operations in the window. The throughput columns divide by this rather than by wall-clock time. Ten retrieves running side by side for one second count as ten seconds, so the figures describe how fast one operation moves data, not how much the instance moves per second overall.

**Completed.** An operation that ended as *success* or *warning*. Latency, the time breakdown and throughput cover completed operations only. Failed and aborted operations are counted but never averaged in, so one timeout cannot distort the percentiles.

**Units.** Durations are shown in µs, ms, s, or minutes and hours, whichever keeps the number short. Sizes use decimal units: 1 kB = 1000 bytes, 1 MB = 1000 kB. A dash (—) means zero, or nothing to show.

**Retrieve cache.** With a DIMSE backend, a line under the time range shows its WADO-RS retrieve cache (`[dimse_client] retrieve_cache`): instances and bytes held against the cap, and how many `/metadata`, bulk data, frame and WADO-RS retrieve requests it answered (hits) or had to retrieve from the PACS for (misses) since the start. A viewer loading a series should show one miss for the `/metadata`, then hits.

---

## Clients

Who sent the operations. The gateway tells clients apart as follows:

- **AE title**: a DIMSE requester, by its calling AE title. Several hosts may share one AE title; **Seen at** lists the addresses its associations came from (up to 8, most recent last).
- **address**: an HTTP requester (DICOMweb or FHIR), by its IP address. The port is left out, because it changes with every connection. Behind a reverse proxy or NAT, every client shows as the proxy's address.
- **SEND-RS**: a SEND-RS destination, by its host and port. The gateway is the sender here. The requester who asked for the transfer is not recorded.

The gateway keeps each client's last 200 operations separately, so a busy client (a modality sending a large study, a viewer polling) cannot push a quiet client's operations out of the chart and the tables. Up to 32 clients are held at once. When a new client arrives beyond that, the one that has gone longest without an operation is forgotten, together with its rows and per-client figures. The note under the table says how many were forgotten. The all-client summaries keep counting them.

| Column | Meaning |
|---|---|
| (box) | Selects the client; clicking anywhere on the row does the same. |
| **Client** | The AE title, address or destination host. |
| **Type** | AE title, address or SEND-RS, as above. |
| **Protocols** | The frontends it used. |
| **Seen at** | For an AE title, the addresses its associations came from. |
| **Ops** | Operations in the **summaries** window, all kinds together. |
| **Failed** | Failed or aborted operations in the window. |
| **p50 / p95** | Latency over all its completed operations in the window. Kinds are mixed here, so this is an overview; the [Operations summary](#operations-summary) with the client selected breaks it down by kind. |
| **Last seen** | Time since its last operation. |
| **Held** | Operations held for the chart and the tables, at most 200. |

**Selecting clients** narrows the tab to them: the [Operations summary](#operations-summary), which the gateway then merges over the selected clients only, the [chart](#latency-over-time-chart), [Recent operations](#recent-operations), and [Recent associations](#recent-associations), which then lists the associations the selected AE titles opened. The *DIMSE associations* and *Backend requests* summaries keep covering every client. The selection is remembered by this browser; **clear selection** returns to every client. The **protocol** filter hides clients that did not use that protocol, unless they are selected.

---

## Operations (summary)

One row per operation kind that has been measured, in a fixed order: DIMSE first, then DICOMweb, then FHIR. A kind with nothing in the selected window is left out. With [clients](#clients) selected, the figures cover only their operations. Hover a column heading for a short reminder of its meaning.

| Column | Meaning |
|---|---|
| **Operation** | The kind of request: `C-ECHO`, `C-FIND`, `C-GET`, `C-MOVE`, `C-STORE`, `QIDO-RS studies` / `series` / `instances`, `WADO-RS study` / `series` / `instance`, `WADO-RS metadata` / `bulk data` / `frames`, `STOW-RS`, `DELETE`, `SEND-RS`, `Changes feed`, `FHIR`. |
| **Via** | The backend that served it: `archive` (local archive), `dicomweb` (DICOMweb backend) or `dimse` (DIMSE backend). |
| **OK** | Operations that succeeded: DIMSE status `0x0000`, or an HTTP `2xx`. |
| **Warn** | Operations that completed only partly. DIMSE: a warning status — `0x0001`, `0x0107`, `0x0116`, or any `0xBxxx`, e.g. a C-GET where some sub-operations failed. HTTP: a STOW-RS answered with `202`, meaning only some instances were stored. For SEND-RS: a transaction that ended with a warning. |
| **Failed** | Operations that failed: any other DIMSE status, any HTTP status outside `2xx`, or a SEND-RS transaction that failed. An HTTP response that broke off after its status had already gone out also counts here — a WADO-RS stream cut short still reads `200`, but it did not succeed. |
| **Aborted** | HTTP requests whose client went away before the response was complete, e.g. a download cancelled mid-stream. A DIMSE operation is judged by its final status only and never appears here. |
| **p50** | Median total time: half of the completed operations finished within this. |
| **p95** | 95 % of the completed operations finished within this. |
| **p99** | 99 % of the completed operations finished within this. With fewer than 100 operations in the window this is close to, or equal to, **Max**. |
| **Max** | The slowest completed operation, exact. |
| **Receive** | Mean receive time per completed operation. A dash for kinds that carry no payload. |
| **Backend** | Mean backend wait per completed operation. A second line splits it further; see [Archive split](#archive-split), [DICOMweb split](#dicomweb-split) and [DIMSE split](#dimse-split) below. |
| **Script** | Mean pipeline script time, averaged over the completed operations a pipeline ran for. A dash for every other kind and backend. Hidden like the other phase columns. |
| **Gateway** | Mean time in the gateway itself per completed operation. |
| **Delivery** | Mean delivery time per completed operation. |
| **First** | Mean time from the start to the *first result*, averaged over the operations that produced one. The first result is the first C-FIND pending response; the first instance delivered, for C-GET, C-MOVE and SEND-RS; or, for HTTP requests, the moment the response headers are ready. A large gap between **First** and **p50** means the requester starts receiving quickly but the rest takes long. |
| **Inst/s** | Instances moved per second of operation time. For a query, instances are its matches. |
| **MB/s** | Megabytes of payload moved per second of operation time. |

Percentiles are accurate to about 9 %. Each shows the upper edge of the range it falls in, never more than **Max**, so "p95 = 120 ms" always reads "95 % finished within 120 ms".

### Archive split

With the local archive backend, the **Backend** cell of this table and of the recent-operations table carries a second line:

```
db 0.4 ms · file 1.1 ms · wait 20 µs · resume 90 µs
```

The four figures are measured inside the archive itself:

| Part | Meaning |
|---|---|
| **db** | SQLite: getting a connection from the pool, then running the query or insert. |
| **file** | Reading or writing the instance files on disk. An instance of 4 MB or more is not read up front but from its file while it is being sent; those reads count here too, and as backend time, never as delivery. |
| **wait** | How long the archive's work waited for a free worker thread before it could start. |
| **resume** | The archive's result was ready, but the request had not been scheduled again to pick it up. |

How to read them:

- **db** large: the database is the bottleneck, e.g. a query without a narrowing key, or a slow disk under the database file.
- **file** large: file storage is the bottleneck, e.g. large instances or a slow or network-mounted archive directory.
- **wait** large: every archive worker thread was busy.
- **resume** large while **wait** stays small: the gateway's own request-handling threads are busy.
- **wait** and **resume** both large: the machine is short of CPU.

In the summary table these are means over the operations the archive timed. For a retrieve of many instances, files are read ahead while earlier instances are still being delivered, so the four can add up to more than the backend wait. C-ECHO and DELETE are not split.

### DICOMweb split

With the DICOMweb backend, the **Backend** cell carries a second line listing the parts that were not zero:

```
server 42 ms · download 310 ms · wait 12 ms · retry 1.1 s
```

The gateway times every HTTP request it makes to the DICOMweb server for an operation:

| Part | Meaning | A large value points at |
|---|---|---|
| **wait** (connection wait) | A parallel download waiting for a connection from the retrieve pool. Only retrieves above `parallel_retrieve_threshold` fetch in parallel. A download keeps its connection until its instance has been handed on, so that memory stays bounded. | With a large **Delivery**: the requester or destination taking instances more slowly than they download; the downloads are waiting for it. Otherwise `max_parallel_connections` is set too low, or other retrieves are holding the pool. |
| **upload** | Sending STOW-RS bodies. | Bandwidth to the server. |
| **server** | From a request being sent until its response headers arrived. For a STOW-RS it starts once the last body byte has been handed over, so a large instance on a slow link shows as upload, not server. Setting up a new TCP or TLS connection counts here too. | The server taking long to answer, or a long network round trip. |
| **download** | Waiting for the next part of a response body. Time spent waiting for the requester to take the data already downloaded is not in it; that is delivery. | Bandwidth from the server. |
| **decode** | Parsing a QIDO-RS JSON answer. | A C-FIND or query with a very large answer. |
| **retry** (retry pause) | Pausing before sending a request again after the server answered `503` or `429`. | The server shedding load. |
| **resume** | A result was ready, but the operation had not been scheduled again to pick it up. | The gateway's own request-handling threads being busy. |

Each figure is the wall time during which *at least one* of the operation's requests was in that part. Parallel downloads are therefore not counted twice. Parts can still overlap each other: on the parallel path, one download can be waiting for a connection while another is downloading. The parts can therefore add up to more than the backend wait.

In the summary table these are means over the operations the DICOMweb backend timed. Requests the gateway makes on its own are not timed, such as the connection check at startup. Neither are the STOW-RS requests a SEND-RS sends to its destination: those are delivery, not backend.

### DIMSE split

With the DIMSE backend — a PACS reached by C-FIND, C-GET, C-MOVE and C-STORE — the **Backend** cell carries a second line listing the parts that were not zero:

```
associate 30 ms · wait 120 ms · stream 2.4 s
```

The gateway times every association it opens to the PACS for an operation:

| Part | Meaning | A large value points at |
|---|---|---|
| **permit** (permit wait) | Waiting for one of the backend's outbound-association slots (`max_connections`). A retrieve holds its slot for the whole transfer, recovery included. | `max_connections` set too low, or other operations holding the slots — often one slow retrieve. With **Delivery** large as well, the requester is what is slow, and the retrieve is holding its slot while waiting for it. |
| **associate** | Connecting, negotiating the association, and the TLS handshake where DICOM-TLS is used. The pauses before retrying an association the PACS turned away as busy (a transient A-ASSOCIATE-RJ) count here too. | A slow or busy PACS. Nothing is pooled, so every operation pays this once: a viewer's study → series → instances walk costs three handshakes. |
| **wait** | From the request PDU going out until the PACS's first response to it: the first C-FIND-RSP, the first C-STORE sub-operation of a C-GET, or the first C-MOVE-RSP. | The PACS thinking: query planning, or the first instance being fetched from its own storage. |
| **stream** | Awaiting further PDUs of a transfer. The wait for the requester to take an instance already received is **not** in it; that is delivery. | Bandwidth from the PACS, or its maximum PDU length (see `max_pdu_length`). |
| **send** | A C-STORE dataset going out, until its C-STORE-RSP. | Bandwidth to the PACS, for a STOW-RS forwarded to it. |
| **resume** | A result was ready, but the operation had not been scheduled again to pick it up. | The gateway's own request-handling threads being busy. |

Each figure is the wall time during which *at least one* of the operation's associations was in that part, so parallel retrieve associations are not counted twice; as with the DICOMweb split, the parts can still overlap each other and add up to more than the backend wait.

A retrieve that needed a recovery pass shows more than one association: the first C-GET, the inventory C-FIND, and one C-GET per group of classes recovered. Each is a row in [Backend requests](#backend-requests-summary) and a line in the operation's detail waterfall.

---

## DIMSE associations (summary)

Up to two rows covering the DIMSE associations that *ended* in the selected window, one per direction:

- **↓ in**: associations a peer opened to the gateway. Each is timed from the moment its TCP connection is accepted until it ends. Connections turned away by the admission limits never become associations and are not counted; the log records those.
- **↑ out**: associations the gateway opened. Each is timed from the first connect attempt until it ends. Two kinds, told apart by the word beneath the arrow in the **Recent associations** table:
  - **destination** — the C-STORE associations opened to deliver a C-MOVE, or a SEND-RS to a DIMSE destination. These C-STOREs are sub-operations of the C-MOVE or SEND-RS that opened the association, and are counted in that operation's row. They are not operations of their own. A move spread over several associations (`cmove_associations`) shows one outbound association for each.
  - **backend** — the associations the DIMSE backend opened to reach the PACS for an operation: one per C-ECHO, C-FIND, C-GET, C-MOVE or C-STORE, plus one more for each recovery pass of a C-GET. **Setup** for these is the *associate* phase of the [DIMSE split](#dimse-split); a **Failed** one is a PACS that refused the association.

The two rows are kept apart because the gateway's own associations tell you nothing about how peers use it. A row with no associations in the window is left out.

| Column | Meaning |
|---|---|
| **Dir** | ↓ in or ↑ out, as above. |
| **Released** | Associations closed normally with A-RELEASE: by the peer (in), or by the gateway once the destination answered (out). |
| **Idle timeout** | Associations the gateway closed because nothing arrived within the idle window. |
| **Aborted** | Associations ended by an A-ABORT, whichever side sent it. The gateway aborts after a receive error, for example when the peer drops the connection. |
| **Failed** | Associations that never got going: negotiation failed (rejected, TLS handshake failure, unreadable data, or a connection the destination refused), a destination that stayed at its association limit, or, with the archive backend, the association was accepted and then aborted because the caller is not in `allowed_callers`. These are only counted; they are left out of every other column. Outbound, the extra associations of a parallel C-MOVE that the destination refuses show up here. The move carries on over the associations it already has. |
| **p50** | Median association duration: half of the released, idle-timed-out and aborted associations lasted at most this long. An association closed by the idle timeout includes the whole idle window, so many idle timeouts push these figures up. |
| **p95** | 95 % of those associations lasted at most this long. |
| **Max** | The longest of those associations, exact. |
| **Setup** | Mean time from TCP accept to A-ASSOCIATE-AC being sent (in), or from the first connect attempt to A-ASSOCIATE-AC being received (out), including the TLS handshake where TLS is used. Outbound, it also includes the pauses between retries when the destination rejected the association as busy. A high value with a low **p50** points at TLS or a slow network, not at the operations. |
| **Ops / assoc** | Mean number of operations per association (in), or of C-STOREs (out). A value near 1 inbound means clients open a new association for every request; for many small requests, reusing one saves the **Setup** each time. |
| **Instances** | Total instances moved over those associations, summed over their operations. |
| **Size** | Total payload bytes moved over those associations. |

---

## Backend requests (summary)

Shown once the backend has made a request for an operation. With a DICOMweb backend, one row per kind of HTTP request: `QIDO-RS`, `WADO-RS`, `STOW-RS`, and `Echo` (the probes a C-ECHO sends to check the server). With a DIMSE backend, one row per DIMSE command — `C-ECHO`, `C-FIND`, `C-GET`, `C-MOVE`, `C-STORE` — where one *request* is one command driven on one association. It follows the **summaries** window. The **protocol** and **operations** filters do not apply: this is the backend's view, whatever the requests were made for. Requests of an operation kind that is not recorded are not counted either.

A request that the gateway sends again after a `503` or `429` counts once, as retried.

| Column | Meaning |
|---|---|
| **Requests** | Requests made in the window. |
| **Failed** | Requests that got no response, were answered with a status outside `2xx` — for the DIMSE backend, a status other than `0x0000`, a warning about failed sub-operations included — or whose body broke off. |
| **Aborted** | Requests whose response body was not read to the end, because the operation stopped reading, e.g. a requester that went away mid-retrieve. |
| **Retried** | Requests answered only after at least one retry. |
| **Headers p50 / p95** | Time from the request's first attempt until the response headers of the answer the gateway used, retries included. For the DIMSE backend: until the PACS's first response to the command. |
| **p50 / p95 / Max** | Time from the first attempt until the response was read to the end. |
| **MB/s down** | Megabytes received per second spent waiting for body bytes, per request — for the DIMSE backend, per second spent awaiting further PDUs of a transfer. Parallel downloads and parallel associations each count their own time, so this is the rate of one of them. |
| **Sent** | STOW-RS body bytes, or C-STORE dataset bytes, sent. |

The durations cover requests that were answered and read to the end, whatever their status. They are measured from the first attempt, so a parallel download's wait for a connection — and a DIMSE operation's wait for an association slot and its handshake — is left out: that wait is the gateway's own limit, not the server's latency. Percentiles are accurate to about 9 %, as elsewhere.

---

## Latency over time (chart)

Not a table, but it plots the same operations as the table below. Each dot is one operation. Its position across marks when it finished; its height marks its total time, on a logarithmic scale — a C-ECHO and a whole-study retrieve can differ by five orders of magnitude. A hollow dot is an operation that failed or was aborted. Hover a dot for a summary; click it to open the detail dialog described below. When the axis spans more than one day, its labels show the date (`MM-DD HH:MM`).

**show** picks the layout:

- **one chart**: every operation shown, on one chart. Colour marks the protocol. With two or more [clients](#clients) selected, colour marks the client instead: the first three selected get a colour each, kept for as long as they stay selected, and any further ones share a grey. The legend names them, and so does a swatch in the clients table.
- **one chart per client**: a small chart for each selected client, or for every client when none is selected (busiest first). All use the same time and latency axes, so they can be compared at a glance. Colour marks the protocol. Click a chart's title to select only that client on one chart.

Where the dots would pile up (more dots than half the chart's width in pixels), each short interval of time shows a band instead: a line at the median and shading up to the 95th percentile of its completed operations. Only operations slower than their interval's 95th percentile, failures, and intervals with fewer than five operations stay as dots, so outliers and errors remain visible and clickable.

---

## Recent operations

The newest operations first. The number beside the heading counts how many rows the page holds after filtering: up to 200 per client. The table draws the newest 200 of them; the chart plots all of them. Click a row to open the [operation details](#operation-details).

| Column | Meaning |
|---|---|
| **Time** | When the operation started, in this browser's local time, with the date in front when it was not today. |
| **Operation** | The kind of request, as in the summary table. |
| **Peer** | Who made the request. DIMSE: the calling AE title. HTTP: the client's IP address and port — the address of the last hop, such as a reverse proxy, if one sits in front. SEND-RS: the destination URL the instances were sent to. |
| **Total** | Time from the request starting to arrive until the last response byte left. |
| **Receive** | Time spent receiving the request payload; a dash when there was none. |
| **Backend** | Time spent waiting on the backend, with the [archive split](#archive-split), the [DICOMweb split](#dicomweb-split) or the [DIMSE split](#dimse-split) beneath it. |
| **Gateway** | Total minus receive, backend and delivery: the gateway's own work. |
| **Delivery** | Time spent writing the response to the requester or the destination. |
| **First** | Time from the start to the first result (see **First** in the summary table); a dash when the operation produced none. |
| **Inst** | Instances moved: stored, retrieved or sent — or, for a query, the number of matches. |
| **Size** | Payload bytes moved. |
| **Outcome** | `success`, `warning`, `failed` or `aborted`, with the same meaning as the **OK**, **Warn**, **Failed** and **Aborted** columns of the summary. |

### Operation details

Clicking a row or a chart dot opens a dialog with:

- **Started**, **Protocol**, **Backend** (the **Via** value), **Peer** (**Destination** for SEND-RS), **Client** (see [Clients](#clients)), and **Association** — the DIMSE association's number, which ties the operation to a row in *Recent associations*.
- **Outcome**, with the exact DIMSE status (e.g. `0xB000`) or HTTP status (e.g. `404`).
- What the request was about: the **Study UID**, **Series UID** and **SOP instance** it named — wildcards and blank keys are left out — and the **SOP classes** moved, with a count each. A SOP instance UID also appears when exactly one instance was moved.
- **First result after**, **Instances**, and **Size**, with the average size per instance when more than one was moved. The size per instance is what tells a heavy RT Dose from a light RT Plan in the same retrieve.
- With the DICOMweb backend: **Backend requests**, the number of requests the operation made by kind (e.g. `1 QIDO-RS + 212 WADO-RS · 3 retries`), and **Downloaded** / **Uploaded**, the bytes moved with the rate while the transfer was under way. The rate is measured over the [download](#dicomweb-split) (or upload) time of the whole operation, so parallel downloads count together here.
- With the DIMSE backend: **Backend requests**, the associations the operation opened and what each was for (e.g. `1 C-GET + 1 C-FIND`), and **Received** / **Sent**, the dataset bytes moved with the rate over the [stream](#dimse-split) (or send) time.
- A bar chart of where the time went: receive, backend (with the archive, DICOMweb or DIMSE split beneath it), script (pipelines only), gateway and delivery, each as a share of the total.
- A **Backend requests** table with one row per request, in the order they were queued:

  | Column | Meaning |
  |---|---|
  | **Timeline** | The request on the operation's timeline, from its start (left edge) to its end (right edge). The bar shows when the request waited for a connection, was uploading (STOW-RS), waited for the server, and was downloading. With the DIMSE backend the same four segments read as the wait for an association slot and the handshake, the send of a C-STORE, the wait for the PACS's first response, and the stream of the transfer. On a parallel retrieve it shows how many downloads or associations ran at once, and where they queued. Hover for the figures. |
  | **Request** | The kind, method and path, relative to the backend's `base_url`. Query parameter values are shown only for the same short list as the HTTP request log, such as `limit`, `includefield` and the UIDs. Any other parameter, e.g. a patient's name in a QIDO-RS query, shows by name only. With the DIMSE backend: the command and the scope it named, as `study/<uid>`. |
  | **Status** | The HTTP status of the answer used, or the error for a request that got none. With the DIMSE backend, the DIMSE status word, e.g. `0xB000`. *not read to the end* marks an aborted request. |
  | **Retries** | Times the request was sent again after `503` / `429`. |
  | **Headers** | Time from the first attempt until the response headers arrived — with the DIMSE backend, until the PACS's first response; the column is headed **Response** then. |
  | **Duration** | Time from the request being queued until it was read to the end, including any wait for a connection. |
  | **Size** | Body bytes received, or sent for a STOW-RS or a C-STORE. |

  The dialog fetches the table when it opens; the 2-second poll does not carry it. At most 50 rows are kept per operation, failed and retried requests first, then the slowest. The note above the table says when some were left out. To keep memory bounded, the gateway holds rows for at most 20 000 requests across all operations. Beyond that the oldest operations lose their rows first, and the dialog says the details are no longer held. Their phases and counts stay.

---

## Recent associations

The newest DIMSE associations first, recorded when each one ends. The number beside the heading counts those held, up to 500; the table draws the newest 100. This table is empty unless the protocol filter is *all* or *DIMSE*. With [clients](#clients) selected, it lists only the inbound associations their AE titles opened.

| Column | Meaning |
|---|---|
| **Time** | When the TCP connection was accepted (in) or first attempted (out), in this browser's local time, with the date in front when it was not today. |
| **Dir** | ↓ in: a peer opened it. ↑ out: the gateway opened it, with what it was for beneath — *backend* for one the DIMSE backend opened to serve an operation, *destination* for a C-STORE association to a move or SEND-RS destination. See [the summary](#dimse-associations-summary). |
| **Peer AE** | Inbound: the calling AE title from the A-ASSOCIATE-RQ, or a dash when negotiation never got that far. Outbound: the destination's AE title. |
| **Address** | The peer's IP address and port. |
| **Duration** | From TCP accept (in) or the first connect attempt (out) until the association ended. |
| **Setup** | Until A-ASSOCIATE-AC was sent (in) or received (out); a dash when the association was never accepted. |
| **Ops** | Operations carried on this association, including kinds that are not recorded. Outbound: C-STOREs the destination answered, successful or not. |
| **Inst** | Instances moved over this association, summed over all its operations. |
| **Size** | Payload bytes moved over this association, summed over all its operations. |
| **Outcome** | How it ended — see the table below. |

| Outcome | Meaning | Counted in summary as |
|---|---|---|
| `released` | Closed normally with A-RELEASE: by the peer (in), or by the gateway when its C-STOREs were done (out). | Released |
| `idle timeout` | Nothing arrived within the idle window, so the gateway closed it. | Idle timeout |
| `aborted by peer` | The peer sent A-ABORT. | Aborted |
| `aborted` | The gateway aborted it after a receive error, e.g. the connection dropped. Outbound: a C-STORE got no answer, or the destination did not answer the A-RELEASE. | Aborted |
| `refused` | Accepted, then aborted because the caller is not in `allowed_callers`. Archive backend only. | Failed |
| `negotiation failed` | A-ASSOCIATE never completed: rejected, TLS failure, or unreadable data. Outbound, also a destination that could not be reached. | Failed |
| `rejected: peer busy` | Outbound only: the destination kept rejecting the association as transient (its association limit) until the gateway gave up. | Failed |
