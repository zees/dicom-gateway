# Configuration Reference

The gateway is configured via a TOML file (`config.toml` by default).

```bash
dicom-gateway --config /path/to/config.toml run
```

See [Use Cases](use_cases/index.md) for complete per-scenario configuration examples.

---

## Top-level settings

Must appear before the first `[table]` header.

| Key | Type | Default | Description |
|---|---|---|---|
| `name` | string | — | Human name for this instance. The admin UI, its login and configuration pages, and the archive browser show it in the page title, in a `<meta name="application-name">` tag, and in the header next to the configuration file name |

## `[frontend]` — Frontend settings

| Key | Type | Default | Description |
|---|---|---|---|
| `mode` | string | `"dimse"` | `"dimse"`, `"dicom_web"`, or `"both"` (archive backend only) |
| `tls_cert` | path | — | PEM certificate chain; enables TLS on both frontends when combined with `tls_key` |
| `tls_key` | path | — | PEM private key matching `tls_cert` |
| `tls_version_mode` | string | `"tls_1_3"` | `"tls_1_3"`, `"tls_1_3_with_fallback_1_2"`, or `"tls_1_2"` |
| `tls_dimse_enabled` | bool | auto | Explicitly enable/disable TLS on the DIMSE frontend (default: enabled when cert+key are set) |
| `tls_dicomweb_enabled` | bool | auto | Explicitly enable/disable TLS on the DICOMWeb frontend (default: enabled when cert+key are set) |
| `tls_client_ca` | path | — | PEM CA bundle for verifying inbound client certificates (mTLS); shared by both frontends. Required when a `tls_client_auth_*` mode is not `"off"` |
| `tls_crl` | path | — | PEM certificate revocation list(s) checked for inbound client certificates. Set by the Clients page to the gateway CA's CRL |
| `tls_client_auth_dimse` | string | `"off"` | Client-certificate authentication on the DIMSE frontend: `"off"`, `"optional"`, or `"required"` |
| `tls_client_auth_dicomweb` | string | `"off"` | Client-certificate authentication on the DICOMWeb frontend: `"off"`, `"optional"`, or `"required"` |

## `[frontend.scp]` — DIMSE SCP listener

Used when `frontend.mode = "dimse"` or `"both"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `ae_title` | string | `"DICOM-GATEWAY"` | AE title the gateway advertises |
| `host` | string | `"0.0.0.0"` | Listener bind address |
| `port` | integer | `11112` | Listener TCP port (2762 is the IANA well-known port for DICOM-TLS) |
| `max_pdu_length` | integer | `262144` | Maximum PDU size in bytes |
| `max_associations` | integer | `10` | Maximum concurrent associations |
| `max_associations_per_peer` | integer | elastic | Maximum concurrent associations from a single source IP, so one busy caller cannot consume every slot. Omitted (the default) shares the pool: `max_associations` divided by the number of peers currently connected, so a lone caller may use all of it and gives ground only when another peer appears. A number sets a fixed ceiling instead; `0` disables the cap. A fixed ceiling is rarely what you want — DICOM viewers routinely open one association per image and fan out a whole series at once. |
| `idle_timeout_secs` | integer | `300` | Close an association after this long with no inbound data, or when a write to the peer makes no progress for this long (a peer that stopped reading). Only counts time spent waiting on the peer, so active transfers, however slow, are never cut off. `0` disables the timeout. |
| `shutdown_wait_limit` | boolean | `true` | On a stop or restart (a configuration save, a renewed certificate) the SCP stops accepting and lets open associations finish, while DICOMweb and the admin UI keep serving; see [What a stop or restart waits for](06_operations.md#what-a-stop-or-restart-waits-for). `true`: associations still open after `shutdown_wait_limit_secs` are closed and the stop or restart goes ahead. `false`: it waits as long as they last, so a peer that never goes idle can hold a restart indefinitely. |
| `shutdown_wait_limit_secs` | integer | `900` | The limit for `shutdown_wait_limit`, at most `86400` (a day). It covers the whole wait: associations, pipeline work, accepted sends and open DICOMweb requests, also with `mode = "dicom_web"`. Pipeline work still pending at the limit (a close hook running, emitted instances not yet stored) is dropped. `0` closes open associations at once. |
| `extra_sop_classes` | array of strings | `[]` | Abstract syntaxes to accept on top of the built-in Storage, Query/Retrieve and Verification SOP Classes — typically private (vendor) storage SOP Class UIDs. The accepted set also limits what a C-GET requester can retrieve: an instance whose class the gateway refused on that association fails as a sub-operation. |
| `accept_unknown_sop_classes` | bool | `false` | Accept every abstract syntax a peer proposes, listed or not. For sites that do not know their vendor UIDs in advance. Services the gateway does not implement are then refused per request instead of at negotiation: a C-FIND, C-GET or C-MOVE on an unsupported information model (e.g. Modality Worklist) gets status `0122H`, and a DIMSE-N request (MPPS, Storage Commitment) aborts the association. Each class accepted this way is logged at `info` ("Accepted unlisted abstract syntax …") so it can be moved into `extra_sop_classes`. |
| `cmove_associations` | integer | `5` | Most C-STORE associations a C-MOVE opens to its destination at once, for every destination including `RET<port>` auto-routing. The first opens with the first instance; another opens only while instances wait for a free association, so a small move still uses one. A destination that refuses an extra association, or accepts one and drops it before its first C-STORE completes, gets the rest of the move over the associations it kept; the gateway logs this once per destination at `info`. An instance lost to a dropped association is retried once over another association. `[[move_destinations]] max_associations` overrides it per destination. `0` behaves as `1`. |
| `disabled_services` | array of strings | `[]` | DIMSE services this SCP does not provide, from `"c_echo"`, `"c_find"`, `"c_get"`, `"c_move"`, `"c_store"`. See [Switching services off](#switching-services-off). |

### `[[frontend.scp.pipelines]]` — Pipelines

Each entry is an extra AE title on the SCP whose instances run through a [Rhai](https://rhai.rs/book/) script on their way to the backend: the script can change an instance before it is forwarded and create new instances for the same backend. Associations to `ae_title` or any other AE title are not affected. Alpha; see [Pipelines](11_pipelines.md) for the hooks and functions a script can use. The browser editor edits them on the Frontend → Pipelines tab, with a field for each parameter the script declares.

| Key | Type | Default | Description |
|---|---|---|---|
| `ae_title` | string | — | Called AE title that selects the pipeline. Must differ from `[frontend.scp] ae_title` and from every other pipeline. |
| `script` | path | — | The Rhai script, relative to this file. Compiled when the gateway starts; one that does not compile stops the SCP. |
| `files` | path | — | The only folder the script may read DICOM files from (`load()`), relative to this file. |
| `params` | table | `{}` | Handed to the script as `ctx.params`. When the script declares `parameters()`, checked against it at startup and completed with its defaults; an undeclared name, a wrong type, a missing required value or a missing file is logged as a warning, and the gateway starts anyway. |

```toml
[[frontend.scp.pipelines]]
ae_title = "ADD-SUFFIX"
script   = "pipelines/examples/append_series_description.rhai"
[frontend.scp.pipelines.params]
suffix = " [via gateway]"
```

## `[frontend.dicomweb]` — DICOMWeb HTTP frontend

Required when `frontend.mode = "dicom_web"` or `"both"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `bind_addr` | string | `"0.0.0.0:8080"` | Bind address and port |
| `path` | string | `"/dicomweb"` | URL path prefix |
| `send_request_ttl_secs` | integer | `3600` | Seconds a completed SEND-RS transaction remains queryable before returning 410 Gone; active (Pending) transactions are never expired |
| `max_concurrent_requests` | integer | `100` | HTTP requests handled at once. Requests above the cap are answered `503 Service Unavailable` with `Retry-After: 1` instead of being queued, so callers back off rather than piling work onto the much smaller backend connection pool. `0` disables the cap. |
| `max_concurrent_requests_per_client` | integer | elastic | Concurrent requests allowed from a single source IP, so one client cannot consume the whole request budget. Omitted (the default) shares the budget: `max_concurrent_requests` divided by the number of clients currently connected, so a lone client may use all of it. A number sets a fixed ceiling; `0` disables the per-client cap. Ignored when `max_concurrent_requests = 0`. |
| `disabled_services` | array of strings | `[]` | DICOMweb services this frontend does not offer, from `"qido"`, `"wado"`, `"stow"`, `"send_rs"`. See [Switching services off](#switching-services-off). |
| `public_url` | string | — | The URL clients reach this DICOMweb service at, mount path included, e.g. `"https://pacs.example.org/dicomweb"`. WADO-RS `/metadata` builds its `BulkDataURI`s on it, and STOW-RS its Retrieve URLs. Needed behind a reverse proxy, where the gateway's own scheme and `Host` are not what the client used. Omitted, they are built from the listener's scheme (`http` or `https`), the request's `Host` and `path`. |
| `cors_allowed_origins` | array of strings | `[]` | Origins allowed to call the DICOMweb routes from a browser, e.g. `["http://localhost:3000"]` for an OHIF viewer served on its own port. Only listed origins are answered — there is no wildcard — and preflight requests are answered for `Authorization`, `Accept` and `Content-Type`. Empty sends no CORS headers at all. |
| `encoding` | string | `"both"` | Which instance encodings the frontend serves and accepts. `"binary"`: Part-10 only — WADO-RS study/series/instance retrieve and STOW-RS of `application/dicom`; metadata, bulk data and frames are not offered (404) and a JSON STOW-RS is answered 415. `"json"`: DICOM JSON only — metadata, bulk data, frames and JSON STOW-RS; a WADO-RS instance retrieve is answered 406 and a binary STOW-RS 415. `"both"` offers everything. QIDO-RS answers in JSON whatever this says. The capabilities document lists only what is offered. |

---

## `[backend]` — Backend selection

| Key | Type | Default | Description |
|---|---|---|---|
| `mode` | string | `"archive"` | `"archive"`, `"dicom_web"`, or `"dimse"` |

## `[dicomweb]` — DICOMWeb backend

Required when `backend.mode = "dicom_web"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `base_url` | string | — | Base URL of the DICOMWeb server (no trailing slash) |
| `use_tls` | bool | auto | Explicitly enable/disable TLS (default: inferred from `https://` prefix) |
| `tls_server_name` | string | — | SNI hostname override for TLS verification |
| `tls_ca_cert` | path | — | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | — | Client certificate for mutual TLS |
| `tls_client_key` | path | — | Private key for the client certificate |
| `auth_token` | string | — | Bearer token presented to the backend for clients that cannot authenticate themselves. Used only when the client presented no credential; a client-presented one is relayed instead. See [Authentication](04_authentication.md). |
| `parallel_retrieve_threshold` | integer | — | Instances in a series needed before retrieval switches from one series-level WADO-RS GET to concurrent instance-level GETs. Absent = always serial. |
| `max_parallel_connections` | integer | `20` | Ceiling on concurrent WADO-RS GETs. Process-wide: the cap is shared by every retrieve in flight, not applied per request. The pool divides itself between concurrent retrieves, so a large one cannot monopolise it and a retrieve starting mid-transfer gets connections straight away. Ignored when `parallel_retrieve_threshold` is absent. |
| `acquire_timeout_secs` | integer | `300` | Seconds a retrieve waits for a free connection in that pool before failing the instance. `0` waits indefinitely. Ignored when `parallel_retrieve_threshold` is absent. |
| `disabled_services` | array of strings | `[]` | DICOMweb services the gateway does not use toward this server, from `"qido"`, `"wado"`, `"stow"`. See [Switching services off](#switching-services-off). |
| `encoding` | string | `"binary"` | How instances are exchanged with the server. `"binary"`: WADO-RS and STOW-RS with Part-10 parts, passed through byte for byte. `"json"`: a retrieve fetches the scope's `…/metadata`, then every `BulkDataURI` it names (as stored, `transfer-syntax=*`), and rebuilds each instance as Part-10; a store is a JSON STOW-RS with the bulk data as parts named by their `BulkDataURI`s. The bearer token goes only to bulk data on the server's own origin. The conversion is not byte-identical: DS and IS lose their formatting and the character set becomes `ISO_IR 192`; native pixel data travels as Explicit VR Little Endian, compressed pixel data in its own syntax. `parallel_retrieve_threshold` does not apply; four instances are fetched at a time. |
| `retrieve_cache` | bool | `true` | Used only with `encoding = "binary"` behind `frontend.mode = "dicom_web"` whose `encoding` offers JSON. A server that only speaks Part-10 has no `/metadata`, so the gateway retrieves the scope and makes `/metadata`, bulk data and frames from the retrieved files, keeping them for the requests that follow. Same behaviour, directory and per-token rule as the [DIMSE backend's cache](#dimse_client--dimse-scu-backend). `false` switches `/metadata`, bulk data and frames off for this backend (501). |
| `retrieve_cache_max_bytes` | integer | `4294967296` | As for `[dimse_client]`. |
| `retrieve_cache_idle_secs` | integer | `600` | As for `[dimse_client]`. |
| `retrieve_cache_max_age_secs` | integer | `3600` | As for `[dimse_client]`. |

`base_url` must not point at this gateway's own DICOMWeb listener: a local address (`localhost`, loopback, the bound address) on the listener's port with a path under its mount, or anything under `[frontend.dicomweb] public_url`, is refused at startup.

### DICOMWeb frontend with a DICOMWeb backend

With `frontend.mode = "dicom_web"`, a DICOMWeb backend translates between the binary and the JSON encoding (see [Concepts](02_concepts.md#dicomweb--dicomweb-encoding-translation)). Binary clients in front of a server that only speaks JSON:

```toml
[frontend]
mode = "dicom_web"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
encoding = "binary"

[backend]
mode = "dicom_web"

[dicomweb]
base_url = "https://json-only.example.org/dicomweb"
encoding = "json"
```

A JSON viewer (OHIF) in front of a server that only speaks Part-10:

```toml
[frontend]
mode = "dicom_web"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
encoding = "json"
cors_allowed_origins = ["http://localhost:3000"]

[backend]
mode = "dicom_web"

[dicomweb]
base_url = "https://part10-only.example.org/dicomweb"
encoding = "binary"
retrieve_cache_max_bytes = 8589934592
```

When the server answers a QIDO-RS or WADO-RS request with `503 Service Unavailable` or `429 Too Many Requests`, the gateway sends it again up to three times. It waits as long as `Retry-After` asks, but never more than 2 s per attempt; without that header it waits 100, 500 and 1000 ms. Other errors are reported at once. STOW-RS uploads are not retried.

## `[dimse_client]` — DIMSE SCU backend

Required when `backend.mode = "dimse"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `host` | string | — | Target PACS hostname or IP |
| `port` | integer | — | Target PACS TCP port |
| `calling_ae_title` | string | — | Local AE title for outbound connections |
| `called_ae_title` | string | — | Remote PACS AE title |
| `max_connections` | integer | `10` | Maximum concurrent associations to the PACS, whatever they are for. A connection is held for the whole operation, including an entire C-GET/C-MOVE transfer. A split retrieve takes one per association it uses, but the pool is shared fairly *between operations*: an operation may hold at most `max_connections` divided by the number of operations in flight, so one study download cannot occupy every slot and leave a query waiting for the whole transfer. |
| `acquire_timeout_secs` | integer | `300` | Seconds an operation waits for a free connection before failing with an error the frontend can report. Without it a caller queued behind long transfers waits indefinitely. `0` waits indefinitely (the pre-timeout behaviour). |
| `parallel_retrieve_threshold` | integer | `50` | Instances in a retrieve scope from which the retrieve is split over several C-GET associations. One association carries its instances strictly one after another — `dicom-ul` negotiates no Asynchronous Operations Window, so the PACS waits for each C-STORE-RSP before sending the next instance — which on a 30 ms link costs about a minute of round trips for a 2000-instance study. A study or series retrieve at or above this count first asks the PACS what is in the scope (one C-FIND, on the retrieve's first C-GET association, which then carries the C-GET as well) and then splits it; below it, and for an instance retrieve, nothing extra is asked. `0` keeps one association whatever the size, for a PACS that tolerates only one. |
| `retrieve_associations` | integer | `4` | C-GET associations one split retrieve may use at once. Ignored when `parallel_retrieve_threshold` is `0`. Each takes a connection from `max_connections`, and the pool is shared fairly between operations, so a study download cannot leave a QIDO-RS search queued behind it. |
| `idle_association_secs` | integer | `20` | Seconds a C-FIND or C-ECHO association stays open after its operation, so the next search with the same credential reuses it instead of negotiating a new one — a viewer opening a study sends a burst of QIDO-RS searches, and each would otherwise pay the whole association setup. At most two are kept per credential, associations are never shared between credentials, and none is reused once it is a minute old, which also bounds how long a token that expired meanwhile stays in use. Idle associations count against `max_connections`; an operation that finds no connection free has the oldest idle one released for it, and none is kept idle while an operation waits. A search on a reused association that the PACS closed meanwhile is sent once more on a new one. Kept below the idle timeouts PACSes commonly use. `0` releases every association after its operation. |
| `max_pdu_length` | integer | `262144` | Largest PDU the gateway accepts on an association it opens, in bytes. On a C-GET the *requestor's* maximum bounds the C-STORE PDUs the PACS sends back, so a small value costs a network round trip per fragment of every instance. The same default and meaning as [`frontend.scp.max_pdu_length`](#frontendscp): what the gateway accepts as an SCP is what it asks for as an SCU. It also applies to the C-MOVE sub-operation listener. Capped at 4 MiB. |
| `use_tls` | bool | auto | Explicitly enable/disable TLS (default: inferred from presence of TLS fields) |
| `tls_server_name` | string | — | SNI hostname; presence enables DICOM-TLS |
| `tls_ca_cert` | path | — | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | — | Client certificate for mutual TLS |
| `tls_client_key` | path | — | Private key for the client certificate |
| `auth_token` | string | — | JWT sent as a User Identity sub-item for clients that cannot authenticate themselves. Used only when the client presented no credential; a client-presented one is relayed instead. See [Authentication](04_authentication.md). |
| `retrieve_method` | string | `"c_get"` | `"c_get"` or `"c_move"` |
| `move_aet` | string | — | Local AE title for the C-MOVE listener; required when `retrieve_method = "c_move"`. Accepts `RET<port>` convention. |
| `move_port` | integer | — | TCP port for the local C-MOVE listener; optional when encoded in `move_aet` via `RET<port>`. Bound once at startup, not per retrieve, so concurrent retrieves share it; a port already in use stops the instance starting with a clear message. Sub-operations are routed to their retrieve by Move Originator Message ID, so several retrieves can be in flight at once. |
| `extra_sop_classes` | array of strings | `[]` | Private (vendor) storage SOP Class UIDs to propose on outbound associations to the PACS, on top of the built-in set. Also added to the classes proposed when forwarding PACS instances to a C-MOVE destination. A C-GET that is missing a class not listed here recovers the instances and learns the class on its own (see [SOP Classes Tab](08_sop_classes_tab.md)); listing a class here keeps it proposed for good. The built-in list, these classes and learned classes share the 127 places an association has beside Study Root GET. |
| `disabled_services` | array of strings | `[]` | DIMSE services the gateway does not use toward the PACS, from `"c_echo"`, `"c_find"`, `"c_get"`, `"c_move"`, `"c_store"`. See [Switching services off](#switching-services-off). |
| `retrieve_cache` | bool | `true` | Keep what WADO-RS `/metadata` retrieved. A PACS has no headers-only retrieve, so `/metadata` is a full C-GET — and a viewer asks for every instance's pixel data right after it. With the cache, those bulk data and frame requests, and a WADO-RS retrieve of the same scope, are served from the retrieved files instead of a second C-GET. The cache is in `retrieve-cache/` in the instance directory, readable only by the gateway's user, wiped at every start and stop. An entry is served only to requests with the same bearer token as the one that filled it: with a relayed JWT the PACS decides access per token. `false` switches `/metadata`, bulk data and frames off for this backend (501). |
| `retrieve_cache_max_bytes` | integer | `4294967296` | Largest total size of the cached files (4 GiB); the least recently used instances are evicted beyond it. A series larger than this is retrieved again when its evicted instances are asked for. |
| `retrieve_cache_idle_secs` | integer | `600` | Seconds after its last use a cached instance expires. |
| `retrieve_cache_max_age_secs` | integer | `3600` | Seconds after its retrieve a cached instance expires, however often it is used — bounding how stale it can be relative to the PACS. |

When the PACS turns an association away as transient — typically because it is at its association limit — the gateway retries after 10, 50, 200, 500 and 1000 ms before failing the C-FIND, C-GET, C-MOVE or C-STORE. The operation keeps its connection permit while it waits. A permanent rejection or a failed connection is reported at once, and C-ECHO is never retried.

A QIDO-RS search with `limit` stops the PACS once it has sent the page: after `offset + limit + 1` matches — the one beyond the page is what tells the gateway to send the truncation `Warning` header — the gateway sends a C-CANCEL. A PACS that ignores the cancel still sends every match; the gateway reads and discards the rest, and does not reuse that association.

## Switching services off

Each DIMSE and DICOMweb interface, frontend or backend, can have single services switched off. It is a testing aid: it shows how a client copes with a server that lacks a service, or how the gateway copes with a backend that does, without setting up another server. Every service is on unless listed. A name that is not a service stops the configuration from loading, so a typo cannot leave a service running unnoticed. In the browser UI's configuration form they are the service checkboxes at the end of the **DIMSE Frontend**, **DICOMWeb Frontend**, **DIMSE Backend** and **DICOMWeb Backend** tabs.

```toml
[frontend.scp]
disabled_services = ["c_get"]           # a PACS that only does C-MOVE

[frontend.dicomweb]
disabled_services = ["stow", "send_rs"] # a read-only DICOMweb server

[dimse_client]
disabled_services = ["c_get"]           # retrieve from the PACS by C-MOVE
```

**DIMSE frontend.** A disabled service's SOP classes are refused during association negotiation (`abstract-syntax-not-supported`), as by an SCP that lacks the service. The storage SOP classes are also used by C-GET sub-operations, so they stay accepted while C-GET is enabled. A request that reaches the SCP anyway gets status `0122H` (SOP Class not supported) and the backend is not asked. This happens with C-STORE disabled and C-GET enabled, and under `accept_unknown_sop_classes`. Disabling all five services is refused at startup: an SCP that accepts no SOP class cannot complete association negotiation.

**DICOMweb frontend.** A disabled service's routes are not registered. A request for it gets `404`, or `405` where another service uses the same path: `POST /studies` with STOW-RS disabled and QIDO-RS enabled, or `GET /studies/{uid}` with WADO-RS disabled, since DELETE uses that path too. The `Allow` header of OPTIONS responses and the capabilities document leave the service out. `DELETE` and the `changes` feed keep their own switches, `[archive] allow_delete` and `[archive] changes`.

**Backends.** The gateway never sends a disabled service's request to the backend. An operation that needs that service fails. A DICOMweb client gets `501 Not Implemented`, a STOW-RS store lists the instance as failed, and a DIMSE client gets the usual failure status. Some operations continue by another route:

- DICOMweb backend without QIDO-RS: a large series is retrieved with one series-level request instead of parallel instance-level requests (`parallel_retrieve_threshold` has no effect), and C-GET/C-MOVE propose the full list of built-in storage SOP classes instead of those in the study.
- DIMSE backend with `retrieve_method` disabled: retrieves use the other of C-GET and C-MOVE, and C-MOVE needs `move_aet`. Retrieves fail only when both are disabled.
- DIMSE backend without C-FIND: C-GET no longer recovers instances the PACS failed to deliver, because that recovery lists the instances with C-FIND.

At startup the gateway logs a warning for each interface that has disabled services.

## `[archive]` — Local archive backend

Required when `backend.mode = "archive"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `dir` | path | — | Directory for the DICOM file store |
| `accept_any_aet` | bool | `true` | Accept requests from any calling AE title |
| `allowed_callers` | array | `[]` | Allowlist of allowed callers (see `[[archive.allowed_callers]]`) |
| `allow_delete` | bool | `true` | Enable the non-standard DICOMWeb `DELETE` extension (delete studies/series/instances over HTTP) |
| `allow_patient_edit` | bool | `false` | Let the admin UI's [Patients page](10_patients.md) correct, merge and move patients. Off, the page only lists them |
| `changes` | bool | `true` | Enable the non-standard `{mount}/changes` feed — a change log a client polls with a cursor instead of re-running QIDO |
| `changes_retain` | integer | `100000` | Change-log entries to keep; older ones are pruned. `0` is unbounded. A client offline longer than this window is told to do a full refresh |

### `[[archive.allowed_callers]]`

| Key | Type | Description |
|---|---|---|
| `aet` | string | Allowed calling AE title |
| `ip` | string | Allowed calling IP address |

---

## `[[move_destinations]]` — C-MOVE routing

C-MOVE is only supported on the DIMSE SCP frontend. When a C-MOVE-RQ arrives, the gateway retrieves the requested instances from the backend and pushes them to the move destination via C-STORE SCU. One block per named destination; the AE title is matched case-insensitively against the `MoveDestination` field of incoming C-MOVE-RQ.

| Key | Type | Description |
|---|---|---|
| `ae_title` | string | Destination AE title |
| `host` | string | Target hostname or IP |
| `port` | integer | Target TCP port |
| `send_rs_url` | string | Base URL of the destination STOW-RS endpoint (Supplement 248 alternative sub-operation) |
| `tls_server_name` | string | SNI hostname; presence enables DICOM-TLS for this destination |
| `tls_ca_cert` | path | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | Client certificate for mutual TLS |
| `tls_client_key` | path | Private key for the client certificate |
| `max_associations` | integer | Most C-STORE associations to this destination at once; overrides `[frontend.scp] cmove_associations` (default `5`). Set `1` for a destination that should get one association per move. |

```toml
[[move_destinations]]
ae_title = "WORKSTATION"   # matched against MoveDestination in C-MOVE-RQ
host    = "192.168.1.20"
port    = 11112
# max_associations = 1     # default: [frontend.scp] cmove_associations

# Optional — presence of tls_server_name enables DICOM-TLS for this destination
# tls_server_name  = "workstation.example.org"
# tls_ca_cert      = "/etc/certs/ca.pem"
# tls_client_cert  = "/etc/certs/me.pem"
# tls_client_key   = "/etc/certs/me.key"
```

Multiple destinations can be configured; the gateway matches the AE title case-insensitively.

### Auto-routing — `RET<port>`

When the `MoveDestination` AE title starts with `RET` followed by a decimal port number (e.g., `RET11112`), the gateway automatically routes the transfer back to the requesting host without requiring a named destination entry:

- **Host**: IP address of the incoming TCP connection
- **Port**: the number after `RET`
- **TLS**: disabled

This allows a client to pull images to itself using an AE title like `RET104` without any gateway-side configuration change.

---

## `[log]` — Logging

| Key | Type | Default | Description |
|---|---|---|---|
| `level` | string | `"info"` | `"trace"`, `"debug"`, `"info"`, `"warn"`, or `"error"` |
| `file` | bool | `false` | Write timestamped log files; leave off to log to stdout only |
| `dir` | string | `logs` | Log directory. A relative path resolves against the directory holding the config file, not the working directory |
| `max_file_size` | string / integer | `"10MB"` | Start a new file once the current one reaches this size. Accepts `"10MB"`, `"512KB"` or a byte count; `0` disables size rolling |
| `retain_days` | integer | `30` | Delete this instance's log files once they are older than this many days; `0` keeps them forever |
| `max_files` | integer | `100` | Cap on files kept per instance, applied after `retain_days`; `0` disables the cap |
| `ring_buffer` | bool | `true` | Keep the in-memory log ring that feeds the TUI and `dicom-gateway attach` |

---

## `[admin]` — Browser UI

Each instance can serve its own live dashboard over HTTP. Several gateways in one deployment folder each get their own port, so they stay independently observable.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `false` | Serve the UI at all. Off by default: an instance nobody administers from a browser opens no extra port |
| `bind_addr` | string | `"127.0.0.1:8443"` | Address to serve on. Anything but loopback carries the requirements below |
| `tls_cert` | string | — | Certificate for the admin listener. Setting **both** this and `tls_key` is what makes the listener HTTPS; with neither, it serves plain HTTP. A relative path resolves against the config file's directory |
| `tls_key` | string | — | Private key matching `tls_cert` |
| `tls_version_mode` | string | `"tls_1_3"` | As `frontend.tls_version_mode` |
| `require_client_cert` | bool | `false` | Demand a client certificate, verified against `tls_client_ca` |
| `tls_client_ca` | path | — | CA bundle operator certificates are verified against. Unset, `frontend.tls_client_ca` is used — but never when that is the gateway CA or the bundle holding it; the admin UI then does not start and says why |
| `session_ttl_minutes` | integer | `60` | How long a login stays valid |
| `allow_config_write` | bool | `true` | Permit the UI to write the configuration file. `false` serves the form read-only |
| `allow_token_api` | bool | `false` | Serve `/api/backend/auth-token`, which replaces the backend's fallback `auth_token` at runtime without a restart. Takes no login and no CSRF header — see [Rotating the token at runtime](04_authentication.md#rotating-the-token-at-runtime). Not shown in the web configuration editor |
| `allow_network_without_login` | bool | `false` | Waive the account requirement for a non-loopback `bind_addr`, so the UI is served across the network without a login. For closed test networks only. See [Reaching it across the network](#reaching-it-across-the-network) |
| `allow_network_without_tls` | bool | `false` | Waive the TLS requirement for a non-loopback `bind_addr`, so the UI is served as plain HTTP across the network. For closed test networks only |

### `[[admin.users]]`

| Key | Type | Description |
|---|---|---|
| `name` | string | Account name |
| `password_hash` | string | argon2id PHC string. Never a plaintext password; an account with an empty hash can never authenticate |
| `audit_reader` | bool | Default `false`. May read the audit log under `[atna] enforce`; without `enforce`, any account may. See [Who may read it](12_audit_log.md#who-may-read-it) |

Mint a hash with:

```bash
dicom-gateway admin passwd operator
```

It prompts twice without echoing, then prints a ready-to-paste `[[admin.users]]` block. Accounts are read at startup, so restart the instance afterwards. The command also accepts the password on stdin (`printf 'pw\npw\n' | dicom-gateway admin passwd operator`) for scripted deployment.

**Configuring any account switches the UI to requiring a login** — including on loopback. With no accounts, the UI is served without one, and access is decided by who can open a socket on the machine, exactly as for the observe endpoint; the gateway says so at startup with a `WARN`.

Sessions live in memory: a restart signs everyone out. A session that lapses also closes the live feed it opened, so a tab left open overnight stops receiving data rather than quietly outliving its session.

These accounts are **not** the `[auth]` JWT clients. Those are AE-title-scoped credentials for moving data; these are people who administer the gateway. Keeping them apart is what stops a vendor's transfer token from reconfiguring the instance.

### What the UI does

Two pages. The dashboard shows live state; the configuration form edits `config.toml`.

The form writes through the library's configuration editing code, which the tray's certificate dialog uses too. A save is checked against the real configuration parser first and writes nothing if the result would not start, keeps the previous contents in `config.toml.bak`, and renames the new file into place rather than writing over the old one.

Because the gateway watches its configuration file, a save restarts the instance — which ends every session.

`[admin]` itself is not editable from the browser, and neither is `[observe]`: both are left exactly as they are by a save. Locking yourself out of the UI from inside the UI would be a poor way to find out it works.

Edit `[admin]` in the file instead, with the tray's **Edit** button: whether to serve the UI, the bind address, the certificate and the key. The tray is the right place for it, because choosing a port means choosing one no *other* instance is using, and only the tray sees them all — see [Assigning the ports](06_operations.md#assigning-the-ports). The tray's **Certificate → Admin UI…** creates a self-signed certificate and key and sets both paths. Accounts are never edited by a form; `dicom-gateway admin passwd` writes the hash.

A configuration that has never carried an `[admin]` table does not grow one by being saved.

### What the UI shows

The same live state as the terminal UI, from the same snapshot: open DIMSE associations, activity counters, the last 200 incoming and outgoing transfers with per-instance detail, the log ring with level filtering, the frontend TLS certificate, and the FHIR subscriptions. Deleting a subscription requires `observe.allow_control`, exactly as in the attached TUI.

```toml
[admin]
enabled   = true
bind_addr = "127.0.0.1:8443"
```

### http or https

The admin listener is HTTPS when — and only when — `admin.tls_cert` *and* `admin.tls_key` are both set. It never borrows the `[frontend]` certificate: if it did, merely enabling the UI on a TLS-configured instance would silently produce an HTTPS port, and a browser pointed at `http://` on a TLS listener is answered with a TLS alert that renders as a couple of unreadable characters rather than as any kind of error message.

The startup log therefore prints the URL, scheme included:

```
INFO Admin UI listening (no TLS — loopback only) url=http://127.0.0.1:8443/
```

Copy that URL rather than assembling one from the port.

### Reaching it across the network

The page carries the same transfer metadata the observe socket restricts to the owning user — study, series and SOP instance UIDs, peer AE titles. A non-loopback `bind_addr` is therefore refused unless `admin.tls_cert` and `admin.tls_key` are set and at least one `[[admin.users]]` entry carries a password hash.

On a closed test network where a login is only overhead, `allow_network_without_login = true` waives the account requirement — but not TLS:

```toml
[admin]
enabled   = true
bind_addr = "0.0.0.0:8443"
tls_cert  = "admin-cert.pem"
tls_key   = "admin-key.pem"
allow_network_without_login = true
```

Anyone who can reach the port can then view transfers and edit the configuration; the gateway logs a `WARN` at startup saying so. The setting only permits running *without* accounts — any `[[admin.users]]` entry that is present still switches the login on.

`allow_network_without_tls = true` likewise waives the TLS requirement, so the UI is served as plain `http://` across the network. The two are independent; for a test network with neither:

```toml
[admin]
enabled   = true
bind_addr = "0.0.0.0:8443"
allow_network_without_login = true
allow_network_without_tls   = true
```

Pages — and a password, if accounts are configured — then travel in clear, and the gateway logs a `WARN` for that too. The browser form does not change these two keys; set them in the file.

A refusal disables *the listener only*. The gateway logs the reason at `ERROR` and keeps serving DICOM: a mistake in a UI setting must never take clinical traffic off the air. The same applies to a malformed `bind_addr`.

The admin listener is always separate from the DICOMWeb frontend — its own port, its own router. Never put it behind the reverse proxy that fronts `[frontend.dicomweb]`.

---

## `[pki]` — Gateway CA

The certificate authority the Clients page issues client certificates with. Every key is optional; the defaults are a folder per instance next to the configuration. See [Onboarding clients](09_clients.md#the-gateway-ca).

| Key | Type | Default | Description |
|---|---|---|---|
| `ca_cert` | path | `pki/<instance>/ca.pem` | CA certificate |
| `ca_key` | path | `pki/<instance>/ca.key` | CA private key, written readable by its owner only and never overwritten |
| `crl` | path | `pki/<instance>/crl.pem` | The CRL the CA signs when a client is revoked |

---

## `[atna]` — Audit trail

IHE ATNA: the gateway's audit records and, optionally, strict node authentication. Without `[atna.repository]` or `[atna.audit]` no audit records are made. Edited in the configuration editor under **Logging → Audit trail**. See [Audit Log](12_audit_log.md).

| Key | Type | Default | Description |
|---|---|---|---|
| `enforce` | bool | `false` | ITI-19 strict mode: `validate` refuses any connection carrying patient data that is not mutually authenticated TLS, naming each key to change; see [ATNA strict mode](05_tls.md#atna-strict-mode). Also limits the audit log to `audit_reader` accounts |
| `audit_source_id` | string | `name`, else the host name | `AuditSourceID` of every record |
| `enterprise_site_id` | string | — | `AuditEnterpriseSiteID`, e.g. the hospital's name |

### `[atna.repository]` — Audit repository

Stores the records in this gateway, searchable on the admin UI's Audit page. An empty table switches it on.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | `false` keeps the settings but stores nothing |
| `db` | path | `audit/<instance>.db` | SQLite database. A relative path resolves against the config file's directory |
| `retain_days` | integer | `2190` | Delete records older than this, checked at startup and daily; `0` keeps everything |
| `max_message` | integer | `65536` | Longest message stored whole, in bytes; longer ones are stored truncated and flagged. At least `2048` (RFC 5425) |
| `listen_tls` | string | — | Receive other systems' audit messages as syslog over TLS (RFC 5425), e.g. `"0.0.0.0:6514"`. Needs `[frontend] tls_cert`, `tls_key` and `tls_client_ca`: every sender must present a certificate. See [Receiving from other systems](12_audit_log.md#receiving-from-other-systems) |
| `listen_udp` | string | — | The same over UDP (RFC 5426), e.g. `"0.0.0.0:514"`: neither encrypted nor authenticated. Refused under `[atna] enforce` |
| `allowed_networks` | list | `[]` | Senders accepted on both listeners, as networks (`"10.20.0.0/16"`) or addresses. Empty accepts every sender |

A repository that cannot be opened stops the instance from starting.

### `[atna.audit]` — Sending to an Audit Record Repository

Sends every record to a remote ARR (ITI-20) as syslog. Messages are spooled on disk first and sent from there, so an unreachable ARR loses nothing until the spool is full. Combined with `[atna.repository]`, records are stored locally *and* sent. See [Sending to an Audit Record Repository](06_operations.md#sending-to-an-audit-record-repository).

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | `false` keeps the settings but sends nothing |
| `host` | string | — | The ARR. Required |
| `port` | integer | `6514` for TLS, `514` for UDP | |
| `transport` | string | `"tls"` | `"tls"` (RFC 5425) or `"udp"` (RFC 5426: neither authenticated nor encrypted; refused under `enforce`) |
| `tls_ca_cert` | path | OS trust store | CA, or the ARR's own certificate, to trust. Required under `enforce` |
| `tls_client_cert` | path | `[frontend] tls_cert` | Client certificate for mutual TLS. A client certificate is required under `enforce` |
| `tls_client_key` | path | `[frontend] tls_key` | Goes with `tls_client_cert` |
| `spool_dir` | path | `audit/<instance>-spool` | Where messages wait until the ARR has them |
| `spool_max_bytes` | integer | `104857600` (100 MiB) | Beyond this, new messages are not spooled; the loss is recorded as a Security Alert |

## `[otel]` — Metrics, traces and logs

Sends the gateway's metrics, and its traces and log if you want them, to an OpenTelemetry collector, over OTLP/HTTP with protobuf. Without this section nothing is sent. What is exported, and how to use it, is in [Monitoring](06_operations.md#monitoring).

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | `false` keeps the settings but sends nothing |
| `endpoint` | string | — | Base address of the collector, e.g. `"https://collector.example.org:4318"`; `/v1/metrics`, `/v1/traces` and `/v1/logs` are appended. Required |
| `headers` | table | `{}` | Sent with every export, typically a token: `{ Authorization = "Bearer ..." }`. A secret |
| `tls_ca_cert` | path | OS trust store | CA, or the collector's own certificate, to trust |
| `interval_secs` | integer | `60` | Time between two exports of the metrics. Traces and log lines are sent within seconds |
| `peer_label` | bool | `false` | Label DIMSE operations with the calling AE title. Every AE title adds time series, and any caller can invent one: leave it off on an instance open to unknown callers. Also names the caller in its traces |
| `traces` | bool | `false` | Also send [traces](06_operations.md#traces) of operations and background tasks |
| `sample_ratio` | number | `0.1` | Share of them that is traced, from `0` to `1`. Decided when one starts, so it cannot pick out the failed ones |
| `propagate` | bool | `false` | Continue the trace an HTTP client names in a `traceparent` header, and send that header to the DICOMweb backend. A client can then have its requests traced whatever `sample_ratio` says, and the backend receives your trace IDs: leave it off on an instance open to unknown clients or with another party's backend |
| `logs` | bool | `false` | Also send the [log](06_operations.md#sending-the-log). Its lines name peers, AE titles, UIDs and files |
| `log_level` | string | `"warn"` | What of the log is sent, written like [`[log] level`](#log--logging) and independent of it and of `RUST_LOG` |

A wrong value here is logged as an error, and the gateway runs without any of the three. The section can only be edited in a text editor; saving from the browser leaves it as it is.

The exporter also reads the standard `OTEL_*` environment variables. `OTEL_EXPORTER_OTLP_HEADERS` adds to `headers` and wins for the same name, which keeps a token out of the file. `OTEL_RESOURCE_ATTRIBUTES` adds attributes of your own, e.g. `deployment.environment.name=test`. The keys above win over the variables for the endpoint and the interval.

## Editing the configuration

There are three ways to change `config.toml`:

- **A text editor.** The tray's **Edit** button opens an instance's `.toml` in the desktop's default editor. This is the only way to edit `[admin]`, `[observe]` and accounts, and the way to repair a configuration that no longer starts.
- **The browser admin UI** of a running instance, under **Configuration**. See [Editing the configuration](06_operations.md#editing-the-configuration). Clients — tokens, certificates, move destinations — are managed on its **Clients** page. See [Onboarding clients](09_clients.md).
- **The tray's Certificate menu**, which creates self-signed certificates for the frontend and admin listeners and points the configuration at them. See [Certificates from the tray](06_operations.md#certificates-from-the-tray).
