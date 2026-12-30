# 6 Configuration

## 6.1 General Configuration Parameters

The gateway is configured via a TOML file (default: `config.toml`). Run with `--config /path/to/config.toml`.

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| Frontend mode | `frontend.mode` | string | `"dimse"` | `"dimse"`, `"dicomweb"`, or `"both"` |
| Backend mode | `backend.mode` | string | `"archive"` | `"archive"`, `"dicomweb"`, or `"dimse"` |
| Log level | `log.level` | string | `"info"` | `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"` |
| Log file | `log.file` | bool | `false` | Write timestamped log files under `log.dir` (stdout only if absent) |
| Log directory | `log.dir` | path | `logs` | Relative paths resolve against the config file's directory |
| Log rotation size | `log.max_file_size` | string / integer | `"10MB"` | New file once the current one reaches this size; `0` disables |
| Log retention | `log.retain_days` | integer | `30` | Delete log files older than this; `0` keeps forever |
| Log file cap | `log.max_files` | integer | `100` | Files kept per instance after the age rule; `0` disables |

**Frontend TLS parameters (shared by the DIMSE SCP and DICOMWeb HTTP frontends — see §8.4.2 for security details):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| TLS cert | `frontend.tls_cert` | path | — | PEM certificate chain; with `tls_key`, enables TLS on both frontends |
| TLS key | `frontend.tls_key` | path | — | PEM private key matching `tls_cert` |
| TLS versions | `frontend.tls_version_mode` | string | `"tls_1_3"` | `"tls_1_3"`, `"tls_1_3_with_fallback_1_2"`, or `"tls_1_2"` |
| DIMSE TLS | `frontend.tls_dimse_enabled` | bool | auto | Explicit enable/disable for the DIMSE frontend |
| DICOMWeb TLS | `frontend.tls_dicomweb_enabled` | bool | auto | Explicit enable/disable for the DICOMWeb frontend |
| Client CA | `frontend.tls_client_ca` | path | — | PEM CA bundle for verifying inbound client certificates (mTLS) |
| DIMSE client auth | `frontend.tls_client_auth_dimse` | string | `"off"` | `"off"`, `"optional"`, or `"required"` |
| DICOMWeb client auth | `frontend.tls_client_auth_dicomweb` | string | `"off"` | `"off"`, `"optional"`, or `"required"` |

## 6.2 Configuration of DIMSE Services

### 6.2.5 Storage Service Configuration

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| SCP AE title | `frontend.scp.ae_title` | string | `"DICOM-GATEWAY"` | AE title of the DIMSE SCP |
| SCP host | `frontend.scp.host` | string | `"0.0.0.0"` | Bind address |
| SCP port | `frontend.scp.port` | integer | `11112` | TCP port |
| Max PDU length | `frontend.scp.max_pdu_length` | integer | `262144` | Maximum PDU size in bytes |
| Max associations | `frontend.scp.max_associations` | integer | `10` | Max concurrent inbound associations |
| Max associations per peer | `frontend.scp.max_associations_per_peer` | integer | elastic | Max concurrent associations from one source IP. Omitted = `max_associations` divided by the number of peers connected, so a lone caller may use the whole pool; a number sets a fixed ceiling; `0` disables the cap |
| Association idle timeout | `frontend.scp.idle_timeout_secs` | integer | `300` | Close an association after this many seconds without inbound data, or with a write to the peer making no progress; `0` disables |
| Shutdown wait limit on | `frontend.scp.shutdown_wait_limit` | boolean | `true` | On stop or restart, close associations still open after the limit; `false` waits as long as they last. DICOMweb serves until the associations have ended |
| Shutdown wait limit | `frontend.scp.shutdown_wait_limit_secs` | integer | `900` | Seconds before open associations are closed on stop or restart; `0` closes them at once; at most `86400` |
| C-MOVE associations | `frontend.scp.cmove_associations` | integer | `5` | Max parallel C-STORE associations a C-MOVE opens to its destination; extra ones open only while instances queue up; `0` behaves as `1` |
| Pipelines | `frontend.scp.pipelines` | array of tables | none | Extra called AE titles whose instances run through a script that may change them or create new ones for the backend; see 5.2.5.2 and the configuration reference |

### 6.2.7 Query/Retrieve Service Configuration

**DIMSE SCU backend settings (used when `backend.mode = "dimse"`):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| PACS host | `dimse_client.host` | string | — | Upstream PACS hostname or IP |
| PACS port | `dimse_client.port` | integer | — | Upstream PACS DICOM port |
| Calling AE title | `dimse_client.calling_ae_title` | string | — | AE title used for outbound associations |
| Called AE title | `dimse_client.called_ae_title` | string | — | AE title of the upstream PACS |
| Max connections | `dimse_client.max_connections` | integer | `10` | Max concurrent outbound associations |
| Acquire timeout | `dimse_client.acquire_timeout_secs` | integer | `300` | Seconds an operation waits for a free outbound association before failing; `0` waits indefinitely |
| Max PDU length | `dimse_client.max_pdu_length` | integer | `262144` | Maximum PDU size in bytes the gateway accepts on an association it opens; also applies to the C-MOVE sub-operation listener |
| Parallel retrieve threshold | `dimse_client.parallel_retrieve_threshold` | integer | `50` | Instances in a retrieve scope from which the retrieve is split over several C-GET associations; `0` keeps one |
| Retrieve associations | `dimse_client.retrieve_associations` | integer | `4` | C-GET associations one split retrieve may use at once |
| Retrieve method | `dimse_client.retrieve_method` | string | `"c_get"` | `"c_get"` or `"c_move"` |
| Retrieve cache | `dimse_client.retrieve_cache` | bool | `true` | Keep what WADO-RS `/metadata` retrieved for the bulk data and frame requests that follow; per bearer token; wiped at start and stop |
| Retrieve cache size | `dimse_client.retrieve_cache_max_bytes` | integer | `4294967296` | Largest total size of the cache; least recently used evicted beyond it |
| Retrieve cache idle expiry | `dimse_client.retrieve_cache_idle_secs` | integer | `600` | Seconds after last use an entry expires |
| Retrieve cache max age | `dimse_client.retrieve_cache_max_age_secs` | integer | `3600` | Seconds after its retrieve an entry expires |
| Move AE title | `dimse_client.move_aet` | string | — | Local AE title for C-MOVE listener (required when `retrieve_method = "c_move"`) |
| Move port | `dimse_client.move_port` | integer | — | Local TCP port for C-MOVE listener (optional if encoded in `move_aet` via `RET<port>`) |
| Use TLS | `dimse_client.use_tls` | bool | auto | Explicitly enable/disable TLS on outbound DIMSE connections |
| TLS server name | `dimse_client.tls_server_name` | string | — | SNI hostname for DICOM-TLS |
| TLS CA cert | `dimse_client.tls_ca_cert` | path | — | Custom PEM CA certificate |
| TLS client cert | `dimse_client.tls_client_cert` | path | — | PEM client certificate for mTLS |
| TLS client key | `dimse_client.tls_client_key` | path | — | PEM private key for mTLS |

**C-MOVE named destinations (`[[move_destinations]]` array):**

At least one of (`host` + `port`) or `send_rs_url` must be present per entry.

| Parameter | TOML Key | Type | Required | Description |
|-----------|----------|------|----------|-------------|
| AE title | `ae_title` | string | Yes | Move destination AE title (matched against C-MOVE-RQ MoveDestination) |
| Host | `host` | string | Cond. | Destination hostname or IP — required for C-STORE sub-operations |
| Port | `port` | integer | Cond. | Destination TCP port — required for C-STORE sub-operations |
| STOW-RS URL | `send_rs_url` | string | Cond. | Base URL of the destination STOW-RS endpoint — enables Alternative Sub-operation Mechanism (Supplement 248, §C.4.2.3.1.1) or C-MOVE Proxy Option (§C.4.2.3.1.2) when implemented |
| TLS server name | `tls_server_name` | string | No | SNI hostname for DICOM-TLS (presence enables TLS on the DIMSE connection) |
| TLS CA cert | `tls_ca_cert` | path | No | Custom PEM CA certificate |
| TLS client cert | `tls_client_cert` | path | No | PEM client certificate for mTLS |
| TLS client key | `tls_client_key` | path | No | PEM private key for mTLS |
| Max associations | `max_associations` | integer | No | Max parallel C-STORE associations to this destination; overrides `frontend.scp.cmove_associations` |

Example — destination reachable only via DIMSE C-STORE (current behaviour, unchanged):

```toml
[[move_destinations]]
ae_title = "WORKSTATION"
host = "192.168.1.20"
port = 11112
```

Example — destination reachable via STOW-RS (used once C-MOVE Proxy Option is implemented):

```toml
[[move_destinations]]
ae_title = "CLOUD_PACS"
send_rs_url = "https://cloud.pacs.example.org/wado/studies"
```

Example — destination with both transport options (mixed-mechanism delivery, Supplement 248 §C.4.2.3.1.1.5):

```toml
[[move_destinations]]
ae_title = "REMOTE_PACS"
host = "remote.pacs.example.org"
port = 11112
send_rs_url = "https://remote.pacs.example.org/wado/studies"
```

**Local Archive settings (used when `backend.mode = "archive"`):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| Archive directory | `archive.dir` | path | — | Root directory for stored DICOM files |
| Accept any AET | `archive.accept_any_aet` | bool | `true` | Allow any calling AE title |
| Allowed callers | `archive.allowed_callers` | array | — | AET/IP allowlist (when `accept_any_aet = false`) |

## 6.3 Configuration of DICOM Web Services

### 6.3.2 Studies Web Service Configuration

#### 6.3.2.1 Retrieve Transaction (WADO-RS) Configuration

**Origin Server (frontend):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| Bind address | `frontend.dicomweb.bind_addr` | string | `"0.0.0.0:8080"` | HTTP server bind address:port |
| Base path | `frontend.dicomweb.path` | string | `"/dicomweb"` | URL prefix for all DICOMWeb endpoints |
| Max concurrent requests | `frontend.dicomweb.max_concurrent_requests` | integer | `100` | In-flight HTTP requests handled at once; excess requests get `503` with `Retry-After`. `0` disables the cap |
| Max concurrent requests per client | `frontend.dicomweb.max_concurrent_requests_per_client` | integer | elastic | In-flight HTTP requests per source IP. Omitted = `max_concurrent_requests` divided by the number of clients connected, so a lone client may use the whole budget; a number sets a fixed ceiling; `0` disables the per-client cap |
| Public URL | `frontend.dicomweb.public_url` | string | — | URL clients reach the service at, mount path included; base of `BulkDataURI`s and STOW-RS Retrieve URLs. Omitted = listener scheme + request `Host` + base path |
| CORS origins | `frontend.dicomweb.cors_allowed_origins` | array of strings | `[]` | Browser origins answered with CORS headers; no wildcard; empty = no CORS |
| Encoding | `frontend.dicomweb.encoding` | string | `"both"` | `"both"`, `"binary"` (Part-10 only: no metadata/bulk data/frames, JSON STOW-RS 415) or `"json"` (DICOM JSON only: WADO-RS instance retrieve 406, binary STOW-RS 415) |

**User Agent (backend client — `backend.mode = "dicomweb"`):**

| Parameter | TOML Key | Type | Description |
|-----------|----------|------|-------------|
| Base URL | `dicomweb.base_url` | string | Base URL of the upstream DICOMWeb server |
| Use TLS | `dicomweb.use_tls` | bool | Explicit TLS override (auto-detected from `https://`) |
| TLS server name | `dicomweb.tls_server_name` | string | SNI override |
| TLS CA cert | `dicomweb.tls_ca_cert` | path | Custom PEM CA certificate |
| TLS client cert | `dicomweb.tls_client_cert` | path | PEM client certificate for mTLS |
| TLS client key | `dicomweb.tls_client_key` | path | PEM private key for mTLS |
| Parallel retrieve threshold | `dicomweb.parallel_retrieve_threshold` | integer | Instances in a series needed to switch to parallel instance-level WADO-RS GETs; absent = always serial |
| Max parallel connections | `dicomweb.max_parallel_connections` | integer | Process-wide cap on concurrent WADO-RS GETs across all parallel retrieves (default `20`); the pool is divided between the retrieves in flight |
| Acquire timeout | `dicomweb.acquire_timeout_secs` | integer | Seconds a retrieve waits for a free WADO-RS connection before failing (default `300`; `0` waits indefinitely) |
| Encoding | `dicomweb.encoding` | string | `"binary"` (default): Part-10 WADO-RS/STOW-RS; `"json"`: retrieve via metadata + bulk data, store via JSON STOW-RS, each instance converted (not byte-identical) |

#### 6.3.2.2 Store Transaction (STOW-RS) Configuration

Uses the same frontend/backend settings as the Retrieve Transaction (§6.3.2.1).

#### 6.3.2.3 Search Transaction (QIDO-RS) Configuration

Uses the same frontend/backend settings as the Retrieve Transaction (§6.3.2.1).

#### 6.3.2.4 Send Transaction (SEND-RS) Configuration

**Origin Server (frontend):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| Transaction TTL | `frontend.dicomweb.send_request_ttl_secs` | integer | `3600` | Seconds a completed transaction remains queryable before the GET endpoint returns 410 Gone. Active (Pending) transactions are never expired by TTL. |

The destination URL for each send transaction is supplied by the client as the `destination` query parameter on the POST request; it is not configured on the gateway.

Example:

```toml
[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"
send_request_ttl_secs = 1800   # 30 minutes
```

## 6.4 Configuration of Media Storage Service

Not implemented.

## 6.5 Configuration of Real-Time Video Service

Not implemented.

## 6.6 Configuration of Audit Trail – Syslog

The gateway emits DICOM Audit Messages (PS3.15 Annex A.5) as an IHE ATNA Secure Application. Audit messages are off unless `[atna.audit]` (send) or `[atna.repository]` (store locally) is configured. The audited events are listed in 8.9.

**Transport.** Syslog (RFC 5424) with MSGID `IHE+RFC-3881`, facility 10 (authpriv), severity 5 (notice), the audit message as a UTF-8 body with a BOM. `EventDateTime` is the time the event happened, not the time it was sent.

| Parameter | Configuration key | Default |
|---|---|---|
| Audit Record Repository host | `atna.audit.host` | — (required) |
| Port | `atna.audit.port` | 6514 (TLS), 514 (UDP) |
| Transport | `atna.audit.transport` | `tls`: RFC 5425, TLS 1.2 or 1.3, octet-counting framing. `udp`: RFC 5426, one message per datagram, at most 65 507 bytes |
| CA trusted for the ARR | `atna.audit.tls_ca_cert` | OS trust store |
| Client certificate (mutual TLS) | `atna.audit.tls_client_cert`, `tls_client_key` | `frontend.tls_cert`, `frontend.tls_key` |
| Spool folder | `atna.audit.spool_dir` | `audit/<instance>-spool` |
| Spool limit | `atna.audit.spool_max_bytes` | 100 MiB |
| AuditSourceID | `atna.audit_source_id` | `name`, else the host name |
| AuditEnterpriseSiteID | `atna.enterprise_site_id` | — |

**Delivery.** Each message is written to a disk spool before it is sent and is removed from it once written to the ARR connection. A restart resumes from the spool. Messages may be delivered more than once after a broken connection, but are not lost while the spool has room. When the spool is full, new messages are dropped, and the loss is reported as a Security Alert (Audit Recording Stopped).

**Local repository.** With `[atna.repository]`, the same messages are also stored in a local database and can be searched in the admin UI.

**Receiving (Audit Record Repository).** With `listen_tls` and/or `listen_udp` in `[atna.repository]`, the gateway also receives other systems' audit messages (see 10):

| Parameter | Configuration key | Default |
|---|---|---|
| TLS listener (RFC 5425) | `atna.repository.listen_tls` | — (not listening). Server certificate `frontend.tls_cert`; a client certificate is required and verified against `frontend.tls_client_ca` (and `frontend.tls_crl`); TLS 1.3 and 1.2 |
| UDP listener (RFC 5426) | `atna.repository.listen_udp` | — (not listening) |
| Accepted senders | `atna.repository.allowed_networks` | every address |
| Largest message stored whole | `atna.repository.max_message` | 65 536 bytes (at least 2048); longer messages are stored truncated and flagged |

Every message is stored as received, including messages that are not DICOM audit messages or cannot be parsed, with the sender's address and TLS certificate subject. With `[atna.audit]` configured, received messages are forwarded to that repository unchanged, except to the address they came from.

Operational logging is separate from the audit trail: it goes to stdout or a log file via the `tracing` framework, with timestamps, log level, AE title, peer address, DIMSE command and relevant UIDs. File logging rotates on size (`log.max_file_size`) and prunes on age and count (`log.retain_days`, `log.max_files`).
