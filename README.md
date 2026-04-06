# dicom-broker

A configurable DICOM broker written in Rust, bridging DIMSE and DICOMWeb transports.
Designed to run as a Windows Service or a Linux systemd service.

## Features

### Frontends (inbound)

| Frontend | Protocol | TLS |
|---|---|---|
| DIMSE SCP | C-FIND, C-GET, C-STORE, C-ECHO | DICOM-TLS (PS3.15) |
| DICOMWeb HTTP | QIDO-RS, WADO-RS, STOW-RS | HTTPS |

Both frontends can run simultaneously (`frontend.mode = "both"`) and share the same TLS certificate.

### Backends (outbound)

| Backend | Protocol | TLS |
|---|---|---|
| DICOMWeb | QIDO-RS, WADO-RS, STOW-RS | HTTPS via URL scheme |
| DIMSE SCU | C-FIND, C-GET, C-STORE | DICOM-TLS (PS3.15) |
| Local archive | SQLite + filesystem | — |

### Operation mapping

| Inbound | Outbound |
|---|---|
| C-FIND | QIDO-RS query / archive lookup |
| C-GET | WADO-RS retrieve / archive read |
| C-STORE | STOW-RS store / archive write |
| QIDO-RS | C-FIND / archive lookup |
| WADO-RS | C-GET / archive read |
| STOW-RS | C-STORE / archive write |

---

## Configuration

The broker is configured via a TOML file (default: `config.toml`).
Run with `--config /path/to/config.toml`.

### Scenario 1 — DIMSE SCP → DICOMWeb backend (plain)

Legacy DICOM application connects to the broker, which forwards to a DICOMWeb server.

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

### Scenario 2 — DIMSE SCP → DICOMWeb backend (with DICOM-TLS frontend)

Same as above, but the broker accepts DICOM-TLS connections from the calling AE.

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

### Scenario 3 — DICOMWeb HTTP frontend → DIMSE SCU backend

Web client or viewer connects via DICOMWeb REST API; broker forwards to a PACS via DIMSE.

```toml
[frontend]
mode = "dicomweb"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"

[dimse_client]
host = "pacs.example.org"
port = 11112
calling_ae_title = "BROKER"
called_ae_title  = "PACS"
max_connections  = 10
```

---

### Scenario 4 — DICOMWeb HTTPS frontend → DIMSE-TLS backend

Fully encrypted: HTTPS inbound, DICOM-TLS outbound.

```toml
[frontend]
mode = "dicomweb"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"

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
port = 11112              # or 2762 for DICOM-TLS

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"   # or 8443 for HTTPS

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

### Scenario 6 — DICOMWeb frontend → DICOMWeb backend (proxy)

```toml
[frontend]
mode = "dicomweb"

[backend]
mode = "dicomweb"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"

[dicomweb]
base_url = "https://upstream-pacs.example.org/wado"
```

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
