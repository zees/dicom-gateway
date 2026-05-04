# 6 Configuration

## 6.1 General Configuration Parameters

The broker is configured via a TOML file (default: `config.toml`). Run with `--config /path/to/config.toml`.

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| Frontend mode | `frontend.mode` | string | `"dimse"` | `"dimse"`, `"dicomweb"`, or `"both"` |
| Backend mode | `backend.mode` | string | `"archive"` | `"archive"`, `"dicomweb"`, or `"dimse"` |
| Log level | `log.level` | string | `"info"` | `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"` |
| Log file | `log.file` | string | — | Path for file logging (optional; stdout if absent) |

## 6.2 Configuration of DIMSE Services

### 6.2.5 Storage Service Configuration

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| SCP AE title | `frontend.scp.ae_title` | string | `"DICOM-BROKER"` | AE title of the DIMSE SCP |
| SCP host | `frontend.scp.host` | string | `"0.0.0.0"` | Bind address |
| SCP port | `frontend.scp.port` | integer | `11112` | TCP port |
| Max PDU length | `frontend.scp.max_pdu_length` | integer | `65535` | Maximum PDU size in bytes |
| Max associations | `frontend.scp.max_associations` | integer | `10` | Max concurrent inbound associations |

### 6.2.7 Query/Retrieve Service Configuration

**DIMSE SCU backend settings (used when `backend.mode = "dimse"`):**

| Parameter | TOML Key | Type | Default | Description |
|-----------|----------|------|---------|-------------|
| PACS host | `dimse_client.host` | string | — | Upstream PACS hostname or IP |
| PACS port | `dimse_client.port` | integer | — | Upstream PACS DICOM port |
| Calling AE title | `dimse_client.calling_ae_title` | string | — | AE title used for outbound associations |
| Called AE title | `dimse_client.called_ae_title` | string | — | AE title of the upstream PACS |
| Max connections | `dimse_client.max_connections` | integer | `10` | Max concurrent outbound associations |
| Retrieve method | `dimse_client.retrieve_method` | string | `"c_get"` | `"c_get"` or `"c_move"` |
| Move AE title | `dimse_client.move_aet` | string | — | Local AE title for C-MOVE listener (required when `retrieve_method = "c_move"`) |
| Move port | `dimse_client.move_port` | integer | — | Local TCP port for C-MOVE listener (optional if encoded in `move_aet` via `RET<port>`) |
| Use TLS | `dimse_client.use_tls` | bool | auto | Explicitly enable/disable TLS on outbound DIMSE connections |
| TLS server name | `dimse_client.tls_server_name` | string | — | SNI hostname for DICOM-TLS |
| TLS CA cert | `dimse_client.tls_ca_cert` | path | — | Custom PEM CA certificate |
| TLS client cert | `dimse_client.tls_client_cert` | path | — | PEM client certificate for mTLS |
| TLS client key | `dimse_client.tls_client_key` | path | — | PEM private key for mTLS |

**C-MOVE named destinations (`[[move_destinations]]` array):**

| Parameter | TOML Key | Type | Description |
|-----------|----------|------|-------------|
| AE title | `ae_title` | string | Move destination AE title (matched against C-MOVE-RQ MoveDestination) |
| Host | `host` | string | Destination hostname or IP |
| Port | `port` | integer | Destination TCP port |
| TLS server name | `tls_server_name` | string | SNI hostname (presence enables TLS) |
| TLS CA cert | `tls_ca_cert` | path | Custom PEM CA certificate |
| TLS client cert | `tls_client_cert` | path | PEM client certificate for mTLS |
| TLS client key | `tls_client_key` | path | PEM private key for mTLS |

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

**User Agent (backend client — `backend.mode = "dicomweb"`):**

| Parameter | TOML Key | Type | Description |
|-----------|----------|------|-------------|
| Base URL | `dicomweb.base_url` | string | Base URL of the upstream DICOMWeb server |
| Use TLS | `dicomweb.use_tls` | bool | Explicit TLS override (auto-detected from `https://`) |
| TLS server name | `dicomweb.tls_server_name` | string | SNI override |
| TLS CA cert | `dicomweb.tls_ca_cert` | path | Custom PEM CA certificate |
| TLS client cert | `dicomweb.tls_client_cert` | path | PEM client certificate for mTLS |
| TLS client key | `dicomweb.tls_client_key` | path | PEM private key for mTLS |

#### 6.3.2.2 Store Transaction (STOW-RS) Configuration

Uses the same frontend/backend settings as the Retrieve Transaction (§6.3.2.1).

#### 6.3.2.3 Search Transaction (QIDO-RS) Configuration

Uses the same frontend/backend settings as the Retrieve Transaction (§6.3.2.1).

## 6.4 Configuration of Media Storage Service

Not implemented.

## 6.5 Configuration of Real-Time Video Service

Not implemented.

## 6.6 Configuration of Audit Trail – Syslog

Not implemented. Logging is performed to stdout or a log file via the `tracing` framework. Log entries include timestamps, log level, AE title, peer address, DIMSE command, and relevant UIDs.
