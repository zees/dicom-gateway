# 6 — Runtime View

The sequence diagrams for query, retrieve and SEND-RS as a client sees them are in the manual ([Concepts — Data Flows](../../doc/manual/02_concepts.md#data-flows)). This section covers the flows as they run inside the gateway, including the parts that exist to cope with real backends.

## 6.1 Startup

1. Parse the CLI, load `config.toml`, bring up logging (stdout or rotated file), then run `validate`. An invalid config stops the process with a message naming the table and field. An admin-UI problem only refuses the admin listener.
2. Take the certificate baseline: the TLS files this configuration reads once at startup, their SHA-256 hashes, and which of the TLS configurations built from them work (plan 49). Taken before anything else reads a certificate, so a file replaced during startup counts as a change.
3. Build the Tokio runtime and the `Backend`. The DIMSE backend loads its learned SOP classes, opens its retrieve cache and binds the shared C-MOVE listener. A DICOMweb backend with `encoding = "binary"` behind a frontend offering JSON opens a retrieve cache too.
4. The archive backend opens SQLite and schedules **reconcile** in the background, so listeners accept requests immediately while the index and files are synced.
5. The DIMSE SCP compiles every `[[frontend.scp.pipelines]]` script. One that does not compile, or defines none of the hooks, stops the SCP from starting. Parameters that do not match the script's `parameters()` only log a warning. A pipeline with `on_settled` starts its timer task.
6. Start the configured listeners: DIMSE SCP, DICOMweb (+ FHIR), admin UI, archive browser, observe endpoint.
7. Start the config watcher (mtime poll, 2 s) and the certificate watcher (hash poll, 10 s; not started when no file is watched). The certificate watcher restarts only once two reads agree and every TLS configuration that worked at startup builds from the new files; otherwise it logs one warning per set of contents and keeps the loaded certificates. See ADR-10.

## 6.2 Admission

```mermaid
flowchart LR
    IN[New TCP connection / HTTP request] --> P{PeerLimiter:<br/>per-IP slot free?}
    P -->|no| RJ["DIMSE: A-ASSOCIATE-RJ (recorded)<br/>HTTP: 503 + Retry-After"]
    P -->|yes| G{Global cap free?}
    G -->|no| RJ
    G -->|yes| TLS[TLS / mTLS handshake] --> AUTH[JWT check or token capture] --> OP[Operation]
    OP --> POOL{Backend FairPool<br/>share available?}
    POOL -->|within acquire_timeout| BE[Backend call]
    POOL -->|timeout| E503["503 / DIMSE failure"]
```

The DIMSE slot is claimed before the A-ASSOCIATE-RQ is read, so admission can only use the peer IP. Slots are released before A-RELEASE-RP is sent, so a client that immediately re-associates is not refused at its own limit.

## 6.3 Query (C-FIND / QIDO-RS)

1. The frontend parses the identifier dataset or query parameters into a `FindQuery`.
2. `backend.find(query, token)` becomes a QIDO-RS GET, an outbound C-FIND, or an SQLite SELECT.
3. Results come back as `Vec<InMemDicomObject>` and are sent as C-FIND pending responses or as a DICOM JSON array.

## 6.4 Retrieve (C-GET / WADO-RS)

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as Frontend
    participant BE as Backend
    participant EXT as PACS / DICOMweb / disk

    CL->>FE: C-GET-RQ / GET …/studies/{uid}
    FE->>BE: retrieve(id, token, options)
    BE-->>FE: channel of InstanceData (returned immediately)
    par backend fills the channel
        BE->>EXT: C-GET (parallel assocs) / WADO-RS (parallel above threshold) / file reads
        EXT-->>BE: instances
        BE->>FE: send(instance), bounded by readahead byte budget
    and frontend drains it
        FE->>CL: C-STORE sub-op (transcoded if needed) / multipart part
    end
    FE->>CL: final C-GET-RSP / closing boundary
```

- **Partial failures**: failed sub-operations pass through as DIMSE `0xB000` with the failed count, or as a WADO-RS response without its closing boundary.
- **Backend errors** become 502 (backend failed), 503 (busy: pool, association limit or backend shedding, with `Retry-After`), 504 (no answer in time) or 500 (local archive failed).
- **DICOMweb backend retries** a 503/429 before giving up, since a DIMSE requester cannot back off on an HTTP status.

### DIMSE backend: C-GET SOP-class recovery

A C-GET must propose, up front, a storage context for every SOP class the PACS might send back, and at most 128 contexts fit.

```mermaid
flowchart TD
    A{Requester is a DIMSE SCU?} -->|yes| R[Propose requester's own storage classes]
    A -->|no| B[Propose base list:<br/>built-in + extra_sop_classes + learned]
    R & B --> G[C-GET]
    G --> F{Sub-ops failed for<br/>classes not proposed?}
    F -->|no| DONE[Done]
    F -->|yes| INV[C-FIND inventory of the scope] --> RE[Re-fetch missing instances<br/>on an association proposing their classes]
    RE --> L[Record classes in learned-sop-classes.json] --> DONE
```

If the PACS refuses a UID-list C-GET, the recovery asks for each instance separately.

### DIMSE backend: C-MOVE retrieve

The gateway sends C-MOVE-RQ with `move_aet` as destination. The PACS opens associations to the single shared **move listener**, which routes each C-STORE to the in-flight retrieve by Move Originator Message ID. If that element is missing, the instance goes to the only move in flight, or is refused when several are in flight.

## 6.5 Store (C-STORE / STOW-RS)

1. C-STORE: each instance calls `backend.store`. The DIMSE backend keeps as few outbound associations open as possible.
2. STOW-RS (multipart or DICOM JSON): the parts are parsed while the upload is still arriving and fed into `store_stream`, so the first instance is on its way to the backend while the client still sends the next one. The response carries per-instance success/failure.
3. On the archive: the Part-10 file is written, the index row inserted, a `changes` row appended, and a `SubscriptionEvent` broadcast (see 6.8).

A C-STORE to a pipeline's AE title takes the same path, with script hooks around it (see 6.11).

## 6.6 C-MOVE (frontend) and SEND-RS

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as SCP / DICOMweb
    participant PU as execute_push
    participant BE as Backend
    participant DST as Destination

    alt C-MOVE
        CL->>FE: C-MOVE-RQ (MoveDestination)
        FE->>FE: resolve destination: move_destinations or RET&lt;port&gt;
        FE->>PU: scope = identifier, DimseCStore
    else SEND-RS
        CL->>FE: POST …/send-requests/{uid}?destination=…
        FE-->>CL: 202 + Retry-After
        FE->>BE: find() (background task, execute_send)
        FE->>PU: scopes = matches
    end
    PU->>BE: list_sop_classes (for negotiation)
    loop each scope
        PU->>BE: retrieve()
        BE-->>PU: instances (stream)
        PU->>DST: C-STORE on up to N parallel assocs / STOW-RS
        PU-->>FE: progress counters
    end
    FE-->>CL: C-MOVE-RSP pending/final / GET poll → SendResult
```

The archive browser's send button uses the same pipeline, with a target typed into the page.

## 6.7 Delete and change feed (archive, non-standard)

- `DELETE {mount}/studies/{s}[/series/{r}[/instances/{i}]]` (with `[archive] allow_delete`) removes files and index rows, appends `changes` rows, and returns the count.
- `GET {mount}/changes?since=<seq>` returns changes after the cursor. Without `since` it establishes a cursor at the head. If retention pruning or a lagged broadcast lost changes, the answer is `truncated`, which tells the client to refresh rather than trust its cursor.

## 6.8 FHIR

```mermaid
sequenceDiagram
    participant ST as Archive ingest
    participant BC as broadcast SubscriptionEvent
    participant SUB as Subscription delivery
    participant RP as Remote FHIR push
    participant HK as Subscriber URL
    participant FS as Remote FHIR server

    ST->>BC: instance stored
    alt [fhir] mode = "local"
        BC->>SUB: event
        SUB->>SUB: match active subscriptions (criteria)
        SUB->>HK: POST notification (rest-hook)
    else [fhir] mode = "remote"
        BC->>RP: event
        RP->>FS: upsert Patient + ImagingStudy (OAuth token if configured)
    end
```

FHIR searches (`GET /fhir/Patient`, `/ImagingStudy`) are answered from the archive index. `ImagingStudy.endpoint` points at `dicomweb_endpoint_url` for retrieval.

## 6.9 Configuration change

```mermaid
sequenceDiagram
    participant OP as Operator (admin UI / tray / text editor)
    participant F as config.toml
    participant W as Config watcher
    participant GW as Gateway

    OP->>OP: validate draft (config_edit)
    OP->>F: write .bak, write temp, rename
    W->>F: mtime changed (poll 2 s)
    W->>GW: stop
    GW->>GW: close the DIMSE listener, wait for associations, pipeline work and accepted sends
    Note over OP,GW: DICOMweb and the admin UI still serve; the page says what is waited for
    GW->>GW: close DICOMweb, then the admin UI; archive checkpoint
    GW->>GW: Unix: exec() itself / Windows: spawn new process and exit
    OP->>GW: admin page polls liveness until a new process answers → sign in again
```

The order and its limit are [ADR-29](09_architecture_decisions.md#adr-29-one-bounded-wait-at-a-stop-with-the-web-side-up).

On Windows, a service started by the SCM does not come back this way (see [§11](11_risks_and_technical_debt.md), plan 27).

## 6.10 Observation

- **TUI (`run`)** renders `GatewayState` directly, every 2 s.
- **`attach`** connects to the observe socket, receives `Snapshot`s, rebuilds a `GatewayState` from them and renders it with the same TUI code.
- **Tray** polls every instance's observe socket for counters and state.
- **Admin UI** pushes snapshots over server-sent events about once a second and reconnects on its own after a restart.

## 6.11 Scripted pipeline

An association whose called AE title belongs to a `[[frontend.scp.pipelines]]` entry runs every C-STORE through that pipeline's script (ADR-23). All other services on the association (C-ECHO, C-FIND, C-GET, C-MOVE) behave as usual.

```mermaid
sequenceDiagram
    participant SND as Sender
    participant SCP as SCP handler
    participant PL as Pipeline (Rhai)
    participant EM as Emitter task
    participant BE as Backend

    SND->>SCP: A-ASSOCIATE-RQ (called AE = pipeline)
    loop each C-STORE
        SND->>SCP: C-STORE-RQ
        opt script defines on_receive
            SCP->>PL: on_receive(ctx, ds)
            PL-->>SCP: unchanged / changed dataset / error
        end
        SCP->>BE: store (changed bytes, or original bytes)
        SCP->>SND: C-STORE-RSP (failure if on_receive or store failed)
        opt store succeeded and script defines on_stored
            SCP->>PL: on_stored(ctx, ds)
            PL->>EM: emitted instances
        end
    end
    SND->>SCP: A-RELEASE-RQ / A-ABORT
    SCP->>PL: on_association_closed(ctx) (background)
    PL->>EM: emitted instances
    Note over PL: collect key quiet for its period
    PL->>PL: on_settled(ctx, key, items)
    PL->>EM: emitted instances
    EM->>BE: store_batch (association's token, none for on_settled)
```

- **Inline vs. after the response.** Only `on_receive` stands between the sender and its C-STORE-RSP. `on_stored` runs after the response is out but on the association's task, so it delays the next request on that association, not this one; the hooks of one association therefore run in order. Both are timed as the C-STORE's *script* phase in the Performance tab.
- **Back-pressure.** The emit queue holds at most 64 MiB per pipeline. A hook that emits into a full queue waits until the emitter task has stored earlier batches, so a slow backend slows the sender (through `on_stored`) rather than filling memory.
- **Unchanged instances are forwarded byte for byte.** `on_receive` decodes the dataset only if the script looks past its UIDs, and re-encodes only if it changed something. A changed instance must keep its SOP Class and SOP Instance UID; new instances are emitted from the later hooks instead.
- **Failures.** An `on_receive` error fails that C-STORE. An error in any other hook, a dataset that cannot be encoded, or an emitted instance the backend refuses is logged and never changes what the sender saw.
- **Offline.** `dicom-gateway pipeline-test --ae <AE> --out <dir> <files…>` runs the same hooks over files as one association, then calls `on_settled` for every collected key at once, and writes forwarded and generated instances to an output folder.
