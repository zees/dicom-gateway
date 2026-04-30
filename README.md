# dicom-broker

A configurable DICOM broker written in Rust, bridging DIMSE and DICOMWeb transports.
Designed to run as a Windows Service or a Linux systemd service.

## Features

### Frontends (inbound)

| Frontend | Protocol | TLS |
|---|---|---|
| DIMSE SCP | C-FIND, C-GET, C-MOVE, C-STORE, C-ECHO | DICOM-TLS (PS3.15) |
| DICOMWeb HTTP | QIDO-RS, WADO-RS, STOW-RS | HTTPS |

For the "Local Archive" backend, both frontends can run simultaneously (`frontend.mode = "both"`) and share the same TLS certificate. See "Operation mapping" below.

### Backends (outbound)

| Backend | Protocol | TLS |
|---|---|---|
| DICOMWeb | QIDO-RS, WADO-RS, STOW-RS | HTTPS via URL scheme |
| DIMSE SCU | C-FIND, C-GET, C-STORE | DICOM-TLS (PS3.15) |
| Local Archive | SQLite + filesystem | — |

### Operation mapping

| Inbound | Outbound |
|---|---|
| C-FIND | QIDO-RS query / Local Archive lookup |
| C-GET | WADO-RS retrieve / Local Archive read |
| C-MOVE | WADO-RS / Local Archive read → C-STORE SCU to move destination |
| C-STORE | STOW-RS store / Local Archive write |
| QIDO-RS | C-FIND / Local Archive lookup |
| WADO-RS | C-GET / Local Archive read |
| STOW-RS | C-STORE / Local Archive write |

---

## Configuration

The broker is configured via a TOML file (default: `config.toml`).
Run with `--config /path/to/config.toml`.

---

### Scenario 1 — DIMSE SCP → DICOMWeb backend (plain)

A legacy DICOM application (modality, PACS, workstation) sends DIMSE requests to the broker,
which translates and forwards them to a DICOMWeb server.

```
  ┌─────────────────────┐          ┌───────────────────────┐          ┌─────────────────────┐
  │   Legacy DICOM App  │          │     dicom-broker      │          │   DICOMWeb Server   │
  │  (modality / PACS)  │          │                       │          │  (VNA / cloud PACS) │
  │                     │  DIMSE   │  ┌─────────────────┐  │  HTTPS   │                     │
  │                     │─────────▶│  │  DIMSE SCP      │  │─────────▶│  QIDO-RS / WADO-RS  │
  │  C-FIND / C-GET /   │  TCP     │  │  frontend       │  │          │  STOW-RS            │
  │  C-STORE            │◀─────────│  └────────┬────────┘  │◀─────────│                     │
  │                     │          │           │           │          │                     │
  └─────────────────────┘          │  ┌────────▼────────┐  │          └─────────────────────┘
                                   │  │  DICOMWeb       │  │
                                   │  │  backend        │  │
                                   │  └─────────────────┘  │
                                   └───────────────────────┘
```

```toml
[frontend]
mode = "dimse"

[backend]
mode = "dicomweb"

[scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 11112

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

---

### Scenario 2 — DIMSE SCP → DICOMWeb backend (DICOM-TLS frontend)

Same as Scenario 1, but the broker accepts DICOM-TLS connections so the network path
from the calling AE to the broker is encrypted.

```
  ┌─────────────────────┐          ┌───────────────────────┐          ┌─────────────────────┐
  │   Legacy DICOM App  │          │     dicom-broker      │          │   DICOMWeb Server   │
  │  (TLS-capable)      │          │                       │          │  (VNA / cloud PACS) │
  │                     │ DICOM-   │  ┌─────────────────┐  │  HTTPS   │                     │
  │                     │ TLS ─────▶  │  DIMSE SCP      │  │─────────▶│  QIDO-RS / WADO-RS  │
  │  C-FIND / C-GET /   │  TCP/TLS │  │  frontend (TLS) │  │          │  STOW-RS            │
  │  C-STORE            │◀─────────│  └────────┬────────┘  │◀─────────│                     │
  │                     │          │           │           │          │                     │
  └─────────────────────┘          │  ┌────────▼────────┐  │          └─────────────────────┘
                                   │  │  DICOMWeb       │  │
                                   │  │  backend        │  │
                                   │  └─────────────────┘  │
                                   └───────────────────────┘
```

```toml
[frontend]
mode = "dimse"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dicomweb"

[scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 2762          # IANA well-known port for DICOM-TLS

[dicomweb]
base_url = "https://pacs.example.org/wado"
```

---

### Scenario 3 — DICOMWeb frontend → DIMSE SCU backend (plain)

A DICOMWeb-capable client (viewer, AI application, web frontend) queries the broker via
REST; the broker translates and forwards to a legacy DIMSE-only PACS.

```
  ┌─────────────────────┐          ┌───────────────────────┐          ┌─────────────────────┐
  │   DICOMWeb Client   │          │     dicom-broker      │          │    Legacy PACS      │
  │  (viewer / AI app)  │          │                       │          │  (DIMSE only)       │
  │                     │  HTTP    │  ┌─────────────────┐  │  DIMSE   │                     │
  │  QIDO-RS / WADO-RS  │─────────▶│  │  DICOMWeb HTTP  │  │─────────▶│  C-FIND / C-GET /   │
  │  STOW-RS            │          │  │  frontend       │  │  TCP     │  C-STORE            │
  │                     │◀─────────│  └────────┬────────┘  │◀─────────│                     │
  │                     │          │           │           │          │                     │
  └─────────────────────┘          │  ┌────────▼────────┐  │          └─────────────────────┘
                                   │  │  DIMSE SCU      │  │
                                   │  │  backend        │  │
                                   │  └─────────────────┘  │
                                   └───────────────────────┘
```

```toml
[frontend]
mode = "dicomweb"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"

[dimse_client]
host = "pacs.example.org"
port = 11112
calling_ae_title = "BROKER"
called_ae_title  = "PACS"
max_connections  = 10
```

---

### Scenario 4 — DICOMWeb HTTPS frontend → DIMSE-TLS backend

Fully encrypted end-to-end: HTTPS inbound from the client, DICOM-TLS outbound to the PACS.

```
  ┌─────────────────────┐          ┌───────────────────────┐          ┌─────────────────────┐
  │   DICOMWeb Client   │          │     dicom-broker      │          │    Legacy PACS      │
  │  (viewer / AI app)  │          │                       │          │  (DICOM-TLS)        │
  │                     │  HTTPS   │  ┌─────────────────┐  │ DICOM-   │                     │
  │  QIDO-RS / WADO-RS  │─────────▶│  │  DICOMWeb HTTPS │  │ TLS ────▶│  C-FIND / C-GET /   │
  │  STOW-RS            │  TLS     │  │  frontend       │  │  TCP/TLS │  C-STORE            │
  │                     │◀─────────│  └────────┬────────┘  │◀─────────│                     │
  │                     │          │           │           │          │                     │
  └─────────────────────┘          │  ┌────────▼────────┐  │          └─────────────────────┘
                                   │  │  DIMSE-TLS SCU  │  │
                                   │  │  backend        │  │
                                   │  └─────────────────┘  │
                                   └───────────────────────┘
```

```toml
[frontend]
mode = "dicomweb"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"
path = "/dicomweb"

[dimse_client]
host = "pacs.example.org"
port = 2762
calling_ae_title = "BROKER"
called_ae_title  = "PACS"
tls_server_name  = "pacs.example.org"   # presence enables DICOM-TLS
# tls_ca_cert    = "/etc/certs/ca.pem"  # optional: custom CA (default: OS trust store)
# tls_client_cert = "/etc/certs/me.pem" # optional: mutual TLS
# tls_client_key  = "/etc/certs/me.key"
```

---

### Scenario 5 — Local archive (both frontends simultaneously)

The broker stores and serves DICOM instances from a local file archive backed by SQLite.
Both a DIMSE SCP and a DICOMWeb HTTP server run side-by-side, sharing the same archive.
Modalities store via DIMSE; viewers retrieve via DICOMWeb (or vice versa).

```
  ┌─────────────────────┐          ┌─────────────────────────────────┐
  │    DICOM Modality   │ DICOM-   │           dicom-broker          │
  │   (C-STORE sender)  │ TLS ─────▶  ┌──────────────────────────┐   │
  └─────────────────────┘          │  │      DIMSE SCP           │   │
                                   │  │      frontend (TLS)      │   │
  ┌─────────────────────┐          │  └────────────┬─────────────┘   │
  │    Legacy DICOM AE  │  DIMSE   │               │                 │
  │  (C-FIND / C-GET)   │─────────▶│  ┌────────────▼─────────────┐   │
  └─────────────────────┘          │  │      Local Archive       │   │
                                   │  │  (SQLite + filesystem)   │   │
  ┌─────────────────────┐          │  └────────────▲─────────────┘   │
  │   DICOMWeb Client   │  HTTPS   │               │                 │
  │  (viewer / AI app)  │─────────▶│  ┌────────────┴─────────────┐   │
  └─────────────────────┘          │  │   DICOMWeb HTTP(S)       │   │
                                   │  │   frontend               │   │
                                   │  └──────────────────────────┘   │
                                   └─────────────────────────────────┘
```

```toml
[frontend]
mode = "both"
tls_cert = "/etc/dicom-broker/cert.pem"   # optional; enables TLS on both frontends
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "archive"

[scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 2762              # or 11112 for plain DIMSE

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"   # or 8080 for plain HTTP
path = "/dicomweb"

[archive]
dir = "/var/lib/dicom-broker/store"
accept_any_aet = true

# Optional: restrict which calling AEs are allowed
# [[archive.allowed_callers]]
# aet = "MODALITY1"
# ip  = "10.0.1.50"

[log]
level = "info"
# file = "/var/log/dicom-broker/dicom-broker.log"
```

---

### Scenario 6 — DICOMWeb proxy (DICOMWeb frontend → DICOMWeb backend)

The broker acts as a transparent DICOMWeb gateway, e.g. to add TLS termination,
authentication, or routing in front of a DICOMWeb server.

```
  ┌─────────────────────┐          ┌───────────────────────┐          ┌─────────────────────┐
  │   DICOMWeb Client   │          │     dicom-broker      │          │   DICOMWeb Server   │
  │  (viewer / AI app)  │          │                       │          │  (VNA / cloud PACS) │
  │                     │  HTTPS   │  ┌─────────────────┐  │  HTTPS   │                     │
  │  QIDO-RS / WADO-RS  │─────────▶│  │  DICOMWeb HTTPS │  │─────────▶│  QIDO-RS / WADO-RS  │
  │  STOW-RS            │  TLS     │  │  frontend       │  │          │  STOW-RS            │
  │                     │◀─────────│  └────────┬────────┘  │◀─────────│                     │
  │                     │          │           │           │          │                     │
  └─────────────────────┘          │  ┌────────▼────────┐  │          └─────────────────────┘
                                   │  │  DICOMWeb       │  │
                                   │  │  backend        │  │
                                   │  └─────────────────┘  │
                                   └───────────────────────┘
```

```toml
[frontend]
mode = "dicomweb"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dicomweb"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"
path = "/dicomweb"

[dicomweb]
base_url = "https://upstream-pacs.example.org/wado"
```

---

## C-MOVE destinations

C-MOVE is only supported on the DIMSE SCP frontend.  When a C-MOVE-RQ arrives,
the broker retrieves the requested instances from the configured backend (WADO-RS
or Local Archive) and then pushes them to the move destination via C-STORE SCU.

### Named destinations

Add one `[[move_destinations]]` block per destination AE title:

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

Multiple destinations can be configured; the broker matches the destination AE
title case-insensitively.

### Auto-routing — `RET<port>`

When the `MoveDestination` AE title matches the pattern `RET` followed by a
decimal port number (e.g., `RET104`, `RET11112`), the broker automatically
routes the transfer back to the requesting host without requiring a named
destination entry:

- **Host**: IP address of the incoming TCP connection (the calling AE's IP)
- **Port**: the number after `RET`
- **TLS**: disabled

This allows a client to trigger a push to itself by simply using an AE title
like `RET104`, without any broker-side configuration change.

---

## TLS reference

### Frontend TLS (DIMSE SCP + DICOMWeb, shared certificate)

```toml
[frontend]
tls_cert = "/path/to/cert.pem"   # PEM certificate chain
tls_key  = "/path/to/key.pem"    # PEM private key
```

When set, both the DIMSE SCP and the DICOMWeb HTTP server use this certificate.
Omit both to run without TLS.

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

---

## Building

Prerequisites: Rust toolchain (stable) — see <https://rustup.rs>.

```bash
cargo build --release
```

The resulting binary is at `target/release/dicom-broker` (Linux) or
`target\release\dicom-broker.exe` (Windows).

---

## Installation

### Linux (systemd)

**1. Install the binary and config**

```bash
sudo cp target/release/dicom-broker /usr/local/bin/
sudo mkdir -p /etc/dicom-broker
sudo cp config.toml /etc/dicom-broker/config.toml
```

**2. Create a dedicated service user**

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dicom-broker
```

**3. Create the systemd unit file**

`/etc/systemd/system/dicom-broker.service`:

```ini
[Unit]
Description=DICOM broker service
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/dicom-broker --config /etc/dicom-broker/config.toml run
Restart=on-failure
RestartSec=5
User=dicom-broker
Group=dicom-broker
KillSignal=SIGINT

[Install]
WantedBy=multi-user.target
```

**4. Enable and start**

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now dicom-broker
sudo systemctl status dicom-broker
```

**View logs:**

```bash
journalctl -u dicom-broker -f
```

---

### Windows (Service Control Manager)

All service management subcommands require an **elevated (Administrator) command prompt**.

**1. Install the service**

```cmd
dicom-broker.exe --config C:\ProgramData\DicomBroker\config.toml install
```

**2. Start / stop the service**

```cmd
dicom-broker.exe start
dicom-broker.exe stop
```

Alternatively use `services.msc`, `sc.exe`, or PowerShell.

**3. Remove the service**

```cmd
dicom-broker.exe uninstall
```

**Logs** are written to the path configured under `[log] file` in `config.toml`.
If no file is configured, output goes to stdout (visible when running interactively).

---

## Running interactively

On both platforms the broker can be run in the foreground without installing a service:

```bash
dicom-broker --config config.toml run
```

Press `Ctrl-C` to stop.

## Icon

[Icon by Freepik - Flaticon](https://www.flaticon.com/free-icons/cpu)
