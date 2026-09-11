# Configuration Reference

The gateway is configured via a TOML file (`config.toml` by default).

```bash
dicom-gateway --config /path/to/config.toml run
```

See [Use Cases](use_cases/index.md) for complete per-scenario configuration examples.

---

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
| `idle_timeout_secs` | integer | `300` | Close an association after this long with no inbound data. Only counts time spent waiting for the peer, so active transfers are never cut off. `0` disables the timeout. |

## `[frontend.dicomweb]` — DICOMWeb HTTP frontend

Required when `frontend.mode = "dicom_web"` or `"both"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `bind_addr` | string | `"0.0.0.0:8080"` | Bind address and port |
| `path` | string | `"/dicomweb"` | URL path prefix |
| `send_request_ttl_secs` | integer | `3600` | Seconds a completed SEND-RS transaction remains queryable before returning 410 Gone; active (Pending) transactions are never expired |
| `max_concurrent_requests` | integer | `100` | HTTP requests handled at once. Requests above the cap are answered `503 Service Unavailable` with `Retry-After: 1` instead of being queued, so callers back off rather than piling work onto the much smaller backend connection pool. `0` disables the cap. |
| `max_concurrent_requests_per_client` | integer | elastic | Concurrent requests allowed from a single source IP, so one client cannot consume the whole request budget. Omitted (the default) shares the budget: `max_concurrent_requests` divided by the number of clients currently connected, so a lone client may use all of it. A number sets a fixed ceiling; `0` disables the per-client cap. Ignored when `max_concurrent_requests = 0`. |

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

## `[dimse_client]` — DIMSE SCU backend

Required when `backend.mode = "dimse"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `host` | string | — | Target PACS hostname or IP |
| `port` | integer | — | Target PACS TCP port |
| `calling_ae_title` | string | — | Local AE title for outbound connections |
| `called_ae_title` | string | — | Remote PACS AE title |
| `max_connections` | integer | `10` | Maximum concurrent connections. A permit is held for the whole operation, including an entire C-GET/C-MOVE transfer. Each operation takes exactly one connection, so the pool is already shared evenly between operations first-come-first-served. |
| `acquire_timeout_secs` | integer | `300` | Seconds an operation waits for a free connection before failing with an error the frontend can report. Without it a caller queued behind long transfers waits indefinitely. `0` waits indefinitely (the pre-timeout behaviour). |
| `use_tls` | bool | auto | Explicitly enable/disable TLS (default: inferred from presence of TLS fields) |
| `tls_server_name` | string | — | SNI hostname; presence enables DICOM-TLS |
| `tls_ca_cert` | path | — | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | — | Client certificate for mutual TLS |
| `tls_client_key` | path | — | Private key for the client certificate |
| `auth_token` | string | — | JWT sent as a User Identity sub-item for clients that cannot authenticate themselves. Used only when the client presented no credential; a client-presented one is relayed instead. See [Authentication](04_authentication.md). |
| `retrieve_method` | string | `"c_get"` | `"c_get"` or `"c_move"` |
| `move_aet` | string | — | Local AE title for the C-MOVE listener; required when `retrieve_method = "c_move"`. Accepts `RET<port>` convention. |
| `move_port` | integer | — | TCP port for the local C-MOVE listener; optional when encoded in `move_aet` via `RET<port>` |

## `[archive]` — Local archive backend

Required when `backend.mode = "archive"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `dir` | path | — | Directory for the DICOM file store |
| `accept_any_aet` | bool | `true` | Accept requests from any calling AE title |
| `allowed_callers` | array | `[]` | Allowlist of allowed callers (see `[[archive.allowed_callers]]`) |
| `allow_delete` | bool | `true` | Enable the non-standard DICOMWeb `DELETE` extension (delete studies/series/instances over HTTP) |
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

```toml
[[move_destinations]]
ae_title = "WORKSTATION"   # matched against MoveDestination in C-MOVE-RQ
host    = "192.168.1.20"
port    = 11112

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

## Config GUI

The `dicom-gateway-config` graphical application provides a point-and-click editor for `config.toml`. It also handles JWT token generation (plaintext shown once, hash stored). Build with:

```bash
cargo build --release --bin dicom-gateway-config
```

### Gateway Configuration tab

![Gateway Configuration](images/config_gateway.png)

> _**[Screenshot]** — The Gateway Configuration tab shows frontend/backend mode selection, AE title, host and port fields, and backend URL._

### Archive Configuration tab

![Archive Configuration](images/config_archive.png)

> _**[Screenshot]** — The Archive Configuration tab shows the archive directory path and allowed-callers list._

> _**[Screenshot needed]** — Auth tab: list of registered clients, "Generate token" button, token hash display._

> _**[Screenshot needed]** — TLS tab: certificate and key path fields, TLS version selector._
