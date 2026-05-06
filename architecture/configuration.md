# dicom-broker — Configuration Reference

The broker is configured via a TOML file (default: `config.toml`).
Run with `--config /path/to/config.toml`.

See [usecases.md](usecases.md) for complete per-scenario config examples.

---

## `[frontend]` — Frontend settings

| Key | Type | Default | Description |
|---|---|---|---|
| `mode` | string | `"dimse"` | `"dimse"`, `"dicom_web"`, or `"both"` (archive backend only) |
| `tls_cert` | path | — | PEM certificate chain; enables TLS on both frontends when combined with `tls_key` |
| `tls_key` | path | — | PEM private key matching `tls_cert` |
| `tls_version_mode` | string | `"tls_1_3"` | `"tls_1_3"`, `"tls_1_3_with_fallback_1_2"`, or `"tls_1_2"` |
| `tls_dimse_enabled` | bool | auto | Explicitly enable/disable TLS on the DIMSE frontend (default: enabled when `tls_cert` + `tls_key` are set) |
| `tls_dicomweb_enabled` | bool | auto | Explicitly enable/disable TLS on the DICOMWeb frontend (default: enabled when `tls_cert` + `tls_key` are set) |

## `[frontend.scp]` — DIMSE SCP listener

Used when `frontend.mode = "dimse"` or `"both"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `ae_title` | string | `"DICOM-BROKER"` | AE title the broker advertises |
| `host` | string | `"0.0.0.0"` | Listener bind address |
| `port` | integer | `11112` | Listener TCP port |
| `max_pdu_length` | integer | `65535` | Maximum PDU size in bytes |
| `max_associations` | integer | `10` | Maximum concurrent associations |

## `[frontend.dicomweb]` — DICOMWeb HTTP frontend

Required when `frontend.mode = "dicom_web"` or `"both"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `bind_addr` | string | `"0.0.0.0:8080"` | Bind address and port |
| `path` | string | `"/dicomweb"` | URL path prefix |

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
| `use_tls` | bool | auto | Explicitly enable/disable TLS (default: inferred from `https://` prefix or presence of TLS fields) |
| `tls_server_name` | string | — | SNI hostname override for TLS verification |
| `tls_ca_cert` | path | — | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | — | Client certificate for mutual TLS |
| `tls_client_key` | path | — | Private key for the client certificate |

## `[dimse_client]` — DIMSE SCU backend

Required when `backend.mode = "dimse"` or `frontend.mode = "dicom_web"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `host` | string | — | Target PACS hostname or IP |
| `port` | integer | — | Target PACS TCP port |
| `calling_ae_title` | string | — | Local AE title for outbound connections |
| `called_ae_title` | string | — | Remote PACS AE title |
| `max_connections` | integer | `10` | Maximum concurrent connections |
| `use_tls` | bool | auto | Explicitly enable/disable TLS (default: inferred from presence of TLS fields) |
| `tls_server_name` | string | — | SNI hostname; presence enables DICOM-TLS |
| `tls_ca_cert` | path | — | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | — | Client certificate for mutual TLS |
| `tls_client_key` | path | — | Private key for the client certificate |
| `retrieve_method` | string | `"c_get"` | `"c_get"` or `"c_move"` |
| `move_aet` | string | — | Local AE title for the C-MOVE listener; required when `retrieve_method = "c_move"`. Accepts `RET<port>` convention. |
| `move_port` | integer | — | TCP port for the local C-MOVE listener; optional when encoded in `move_aet` via `RET<port>` |

## `[archive]` — Local archive backend

Required when `backend.mode = "archive"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `dir` | path | — | Directory for the DICOM file store |
| `accept_any_aet` | bool | `true` | Accept requests from any calling AE title |
| `allowed_callers` | array | `[]` | Whitelist of allowed callers (see `[[archive.allowed_callers]]`) |

### `[[archive.allowed_callers]]`

| Key | Type | Description |
|---|---|---|
| `aet` | string | Allowed calling AE title |
| `ip` | string | Allowed calling IP address |

---

## `[[move_destinations]]` — C-MOVE routing

C-MOVE is only supported on the DIMSE SCP frontend. When a C-MOVE-RQ arrives, the broker
retrieves the requested instances from the configured backend and pushes them to the move
destination via C-STORE SCU.

One block per named destination. The AE title is matched case-insensitively against the
MoveDestination field of incoming C-MOVE-RQ.

| Key | Type | Description |
|---|---|---|
| `ae_title` | string | Destination AE title |
| `host` | string | Target hostname or IP |
| `port` | integer | Target TCP port |
| `tls_server_name` | string | SNI hostname; presence enables DICOM-TLS |
| `tls_ca_cert` | path | Custom CA certificate (default: OS trust store) |
| `tls_client_cert` | path | Client certificate for mutual TLS |
| `tls_client_key` | path | Private key for the client certificate |

```toml
[[move_destinations]]
ae_title = "WORKSTATION"   # matched against the MoveDestination field of C-MOVE-RQ
host    = "192.168.1.20"
port    = 11112

# Optional — presence of tls_server_name enables DICOM-TLS for this destination
# tls_server_name  = "workstation.example.org"
# tls_ca_cert      = "/etc/certs/ca.pem"    # custom CA; default: OS trust store
# tls_client_cert  = "/etc/certs/me.pem"    # mutual TLS
# tls_client_key   = "/etc/certs/me.key"
```

Multiple destinations can be configured; the broker matches the destination AE title
case-insensitively.

### Auto-routing — `RET<port>`

When the `MoveDestination` AE title matches the pattern `RET` followed by a decimal port
number (e.g., `RET104`, `RET11112`), the broker automatically routes the transfer back to
the requesting host without requiring a named destination entry:

- **Host**: IP address of the incoming TCP connection (the calling AE's IP)
- **Port**: the number after `RET`
- **TLS**: disabled

This allows a client to trigger a push to itself by simply using an AE title like `RET104`,
without any broker-side configuration change.

---

## `[auth]` — JWT authentication

Optional. When present, both the DICOMWeb HTTP and DIMSE SCP frontends require a valid JWT. When absent, all requests are accepted without authentication.

| Key | Type | Description |
|---|---|---|
| `secret_key` | string | 32-byte HMAC-SHA256 signing key, hex-encoded (64 hex chars). Used only at token generation time; not required for runtime validation. Auto-generated by the config GUI on first save. |
| `clients` | array | List of registered clients (see `[[auth.clients]]`) |

### `[[auth.clients]]`

| Key | Type | Description |
|---|---|---|
| `ae_title` | string | Label for the client (written into the JWT `sub` claim at generation time) |
| `description` | string | Human-readable description (optional) |
| `token_hash` | string | `hex(SHA-256(token_string))` — the plaintext token is never stored |

Tokens are generated by the `dicom-broker-config` GUI. The plaintext is shown once at generation time and cannot be recovered; a lost token must be regenerated.

```toml
[auth]
secret_key = "a1b2c3..."   # 64 hex chars; auto-generated by config GUI if left empty

[[auth.clients]]
ae_title    = "MY_SCANNER"
description = "CT scanner room 3"
token_hash  = "e3b0c442..."   # hex(SHA-256(token)); set by config GUI after generation
```

**Inbound token delivery:**

| Frontend | Mechanism |
|---|---|
| DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| DIMSE SCP | PS3.7 Annex D.3.3.7 User Identity Negotiation, `IdentityType = 5 (JWT)` |

**Token forwarding to backend:**

After validation, the token is forwarded using the backend's native protocol:

| Backend | Forwarding mechanism |
|---|---|
| DICOMWeb | `Authorization: Bearer <token>` on every outbound HTTP request |
| DIMSE SCU | User Identity sub-item (`IdentityType = 5`) in outbound A-ASSOCIATE-RQ |
| Local archive | Not forwarded |

---

## `[log]` — Logging

| Key | Type | Default | Description |
|---|---|---|---|
| `level` | string | `"info"` | `"trace"`, `"debug"`, `"info"`, `"warn"`, or `"error"` |
| `file` | string | — | Log file path; omit to log to stdout only |

---

## TLS reference

### Frontend TLS (DIMSE SCP + DICOMWeb, shared certificate)

```toml
[frontend]
tls_cert         = "/path/to/cert.pem"   # PEM certificate chain
tls_key          = "/path/to/key.pem"    # PEM private key
tls_version_mode = "tls_1_3"            # tls_1_3 (default) | tls_1_3_with_fallback_1_2 | tls_1_2
```

When set, both the DIMSE SCP and the DICOMWeb HTTP server use this certificate.
Omit both to run without TLS. Use `tls_dimse_enabled` / `tls_dicomweb_enabled` to
enable TLS on only one of the two frontends independently.

### Backend DICOMWeb TLS

Enabled automatically by using `https://` in `base_url`.
The OS trust store is used for CA verification by default.

```toml
[dicomweb]
base_url = "https://pacs.example.org/wado"
```

### Backend DIMSE-TLS

```toml
[dimse_client]
tls_server_name  = "pacs.example.org"   # SNI hostname; presence enables DICOM-TLS
tls_ca_cert      = "/path/to/ca.pem"    # optional: custom CA (default: OS trust store)
tls_client_cert  = "/path/to/cert.pem"  # optional: mutual TLS client certificate
tls_client_key   = "/path/to/key.pem"   # optional: mutual TLS private key
```

## Config GUI

The configuration can also changed with the Config GUI application.

### Building

```bash
cargo build --release --bin=dicom-broker-config
```

The resulting binary is at `target/release/dicom-broker-config` (Linux) or
`target\release\dicom-broker-config.exe` (Windows).

### Broker Configuration

![Broker Configuration](images/config_broker.png)

### Archive Configuration

![Archive Configuration](images/config_archive.png)
